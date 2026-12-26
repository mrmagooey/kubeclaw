// e2e/tests/typed_tool_failures.rs
//
// Typed tool failures (docs/specs/2026-10-30-v2-typed-tool-failures.md): through a real turn driven by fake-llm `CALL_TOOL`, the
// channel-http vehicle that declares `tool_events` shows `tool_failures` in the SSE `done` event with the fixed codes and messages,
// the answer text still arrives, and the model-facing capability text names no endpoint; a vehicle that does not declare it sees
// none; a Job-runner error fails only that call.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with the coordinator, channel-http and capability-echo images built from
// this branch, and must run with `--test-threads=1`.
//
// The capability-health note is covered end to end by the last test: a registered-but-unlistable capability (`ghost`: the echo
// server checks the token audience against its own name `echo`, so listing `ghost` fails) shows up as the exact note line at the
// end of the turn's system prompt (fake-llm records `system`), never displaces the user's message (the reply is still the plain
// echo of it) and is not persisted (a second turn gets it again, per turn, and the echo is unchanged). The absence of the note from
// every message is pinned by the coordinator integration tests. The interrupted/cancelled End and the error End are likewise
// integration-only (no deterministic breaker or cancel timing on the cluster). No background-job
// follow-up case: the only background tool fixture (`tool-slow`) has no failing mode, and its deadline test is a timed_out/failed
// race, so a deterministic failed-job `tool_error` follow-up is N/A on the cluster (pinned by the task integration tests).
//
// The runner case uses `badcred` (a declared credential the broker catalog lacks). In `jobs/k8s/` `attempt` that is NOT a
// JobRunner `Err`: `resolved_envs` fails first and `tool_job_failed` returns `JobResult::Error{"the tool could not be run"}`
// (unit-pinned by `resolve_base_url_envs_error_fails_only_this_tool_call`). The wire contract asserted here is identical
// (`tool_unavailable`); the true runner-`Err` conversion is integration-pinned in Task 4.
mod support;

use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use support::*;

const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const USER: &str = "tf-user";
const NATIVE_USER: &str = "e2e-user";

struct Env {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
}

struct HealthEnv {
    env: Env,
    fake_llm_pf: PortForward,
}

/// A fresh instance whose principal holds `capability:echo` (healthy) and `capability:ghost` (registered at the echo endpoint,
/// whose listing fails the audience check, so it is unavailable) whole.
fn health_env(instance: &str) -> Result<HealthEnv> {
    support::ensure_control_plane()?;
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    let credential = seed_e2e_fixture_with_capability_and(
        instance,
        USER,
        &["capability:echo", "capability:ghost"],
        &[("echo", ECHO_ENDPOINT, &[]), ("ghost", ECHO_ENDPOINT, &[])],
        &[],
    )?;
    let credential_file = write_temp_credential(instance, &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start_with_env(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        instance,
        &credential_file,
        &[("KUBECLAW_CHANNEL_DECLARE_TOOL_EVENTS", "false")],
    )?;
    Ok(HealthEnv {
        env: Env { adapter, _coord_pf: coord_pf },
        fake_llm_pf: PortForward::start("fake-llm", 8080)?,
    })
}

fn messages_calls(port: u16) -> Result<Vec<Value>> {
    Ok(fake_llm_call_list(port)?
        .into_iter()
        .filter(|c| c["path"].as_str() == Some("/v1/messages"))
        .collect())
}

fn env(instance: &str, declare_tool_events: bool) -> Result<Env> {
    support::ensure_control_plane()?;
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    let credential = seed_e2e_fixture_with_capability_and(
        instance,
        USER,
        &["capability:echo"],
        &[("echo", ECHO_ENDPOINT, &[])],
        &[
            "--grant-tool",
            "http_get",
            "--register-tool",
            "http_get:tool-http-get:e2e:echo-passthrough",
            "--grant-tool",
            "badcred",
            "--register-tool",
            "badcred:tool-http-get:e2e:no-such-credential",
        ],
    )?;
    let credential_file = write_temp_credential(instance, &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let value = if declare_tool_events { "true" } else { "false" };
    let adapter = ChannelHttpProcess::start_with_env(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        instance,
        &credential_file,
        &[("KUBECLAW_CHANNEL_DECLARE_TOOL_EVENTS", value)],
    )?;
    Ok(Env { adapter, _coord_pf: coord_pf })
}

fn say(env: &Env, text: &str) -> Result<Value> {
    env.adapter
        .say_done(NATIVE_USER, &unique("tf-conv"), text, &unique("tf-key"))
        .with_context(|| format!("turn for {text:?}"))
}

fn failures(done: &Value) -> Value {
    done.get("tool_failures").cloned().unwrap_or(Value::Null)
}

const FAILING_TOOL: &str = "CALL_TOOL:http_get:{\"path\":\"/status/500\"}";
const FAILING_CAPABILITY: &str = "CALL_TOOL:echo__rich:{\"kind\":\"nope\"}";

#[test]
fn a_declaring_channel_http_reports_a_failed_tool_and_a_failed_capability_call_with_fixed_codes_and_messages() -> Result<()> {
    let env = env("tf-declared", true)?;

    let tool = say(&env, FAILING_TOOL)?;
    assert!(
        tool["text"].as_str().unwrap_or_default().starts_with("tool result received:"),
        "the turn completed and the answer text arrived: {tool}"
    );
    assert_eq!(
        failures(&tool),
        json!([{"tool": "http_get", "code": "tool_error", "message": "the tool reported an error"}])
    );

    let cap = say(&env, FAILING_CAPABILITY)?;
    let text = cap["text"].as_str().unwrap_or_default();
    // the model-facing text, taken from the stored tool result the fake LLM echoes: a code, never an endpoint
    assert!(text.contains("capability tool echo__rich failed: mcp_error"), "{text}");
    assert!(
        !text.contains("capability-echo") && !text.contains("svc.cluster.local") && !text.contains("http://"),
        "the capability error names no endpoint: {text}"
    );
    assert_eq!(
        failures(&cap),
        json!([{"tool": "echo__rich", "code": "capability_error", "message": "a service this tool depends on reported an error"}])
    );

    // Positive control: a call that succeeds produces no tool_failures at all.
    let ok = say(&env, "CALL_TOOL:echo__echo:{\"text\":\"fine\"}")?;
    assert!(ok["text"].as_str().unwrap_or_default().contains("fine"), "{ok}");
    assert_eq!(failures(&ok), Value::Null, "absent when empty: {ok}");
    Ok(())
}

#[test]
fn a_channel_http_that_did_not_declare_tool_events_sees_no_tool_failures() -> Result<()> {
    let env = env("tf-undeclared", false)?;
    for directive in [FAILING_TOOL, FAILING_CAPABILITY] {
        let done = say(&env, directive)?;
        let text = done["text"].as_str().unwrap_or_default();
        // control: the failure really happened (the model saw it), the adapter just was not told in a typed field
        assert!(
            text.contains("tool result received:") && (text.contains("upstream returned") || text.contains("failed: mcp_error")),
            "the call failed for the model: {done}"
        );
        assert_eq!(failures(&done), Value::Null, "no tool_failures for an undeclared adapter: {done}");
    }
    Ok(())
}

#[test]
fn a_tool_whose_job_cannot_be_set_up_is_tool_unavailable_for_that_call_and_the_turn_still_completes() -> Result<()> {
    let env = env("tf-runner", true)?;
    let done = say(&env, "CALL_TOOL:badcred:{\"path\":\"/get\"}")?;
    let text = done["text"].as_str().unwrap_or_default();
    assert!(
        text.starts_with("tool result received:") && text.contains("the tool could not be run"),
        "the turn completed with a per-call result (it used to end in turn_error): {done}"
    );
    assert!(done.get("error").is_none(), "{done}");
    assert_eq!(
        failures(&done),
        json!([{"tool": "badcred", "code": "tool_unavailable", "message": "the tool could not be run"}])
    );
    Ok(())
}

const GHOST_NOTE: &str = "capability ghost is currently unavailable; its tools are not offered in this turn";

#[test]
fn an_unavailable_capability_is_noted_in_the_system_prompt_only_never_in_a_message_and_never_persisted() -> Result<()> {
    let h = health_env("tf-health")?;
    let port = h.fake_llm_pf.local_port;
    let conversation = unique("tf-conv");

    // One turn: the LLM calls it made are the /v1/messages calls recorded after `before`.
    let turn = |text: &str| -> Result<(Value, Vec<Value>)> {
        let before = messages_calls(port)?.len();
        let done = h
            .env
            .adapter
            .say_done(NATIVE_USER, &conversation, text, &unique("tf-key"))
            .with_context(|| format!("turn for {text:?}"))?;
        let calls: Vec<Value> = messages_calls(port)?.into_iter().skip(before).collect();
        assert!(!calls.is_empty(), "the turn made no recorded LLM call: {done}");
        Ok((done, calls))
    };
    let check = |label: &str, text: &str, done: &Value, calls: &[Value]| {
        // The user's message is still the newest input: the fake LLM echoes the trailing user message, so a note placed in
        // (or after) the messages would change this reply.
        assert_eq!(done["text"].as_str(), Some(format!("echo: {text}").as_str()), "{label}: {done}");
        for c in calls {
            let system = c["system"].as_str().unwrap_or_default();
            // The note is the operational paragraph of the system prompt; the speaker-label paragraph of an adapter that does not declare
            // its conversations direct (channel-http here) follows it.
            assert!(system.contains(GHOST_NOTE), "{label}: the system prompt carries the ghost note: {c}");
            assert!(!system.contains("capability echo is currently unavailable"), "{label}: a healthy capability gets no note: {c}");
        }
    };

    let first = format!("hello health {}", unique("m"));
    let (done, calls) = turn(&first)?;
    check("first turn", &first, &done, &calls);

    // Not persisted: the second turn (same conversation) echoes only its own text, and the note is there again because it is per turn.
    let second = format!("hello again {}", unique("m"));
    let (done, calls) = turn(&second)?;
    check("second turn", &second, &done, &calls);
    Ok(())
}
