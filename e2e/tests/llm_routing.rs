// e2e/tests/llm_routing.rs
//
// Multiple LLM providers, routing (docs/specs/2026-12-02-v2-multi-llm.md, cycle 7a). The e2e coordinator sets `KUBECLAW_LLM_PROVIDERS` to
// `anthropic=anthropic:anthropic:/anthropic/v1/messages;openai=openai_chat:chat`: it redefines `anthropic` on the prefixed Messages path and declares the second provider
// `openai=openai_chat:chat` (the broker catalog entry `chat`, fake-llm's `/v1/chat/completions`) and routes the model `fake-openai` to it
// (`KUBECLAW_LLM_PROVIDERS` / `KUBECLAW_MODEL_ROUTES` in e2e/manifests/kustomization.yaml). No other test uses that model, so every
// other suite sees no change.
//
// (a) An agent profile on `fake-openai` runs a tool call through the Chat Completions path: the parent turn (the default model) is on
// `/v1/messages`, the run's two model calls (the tool call, then the report) are on `/v1/chat/completions`, the broker stamped its
// credential on them and never forwarded the coordinator's own token, fake-llm accepted the encoded tool names (it answers 400 to a name
// outside `^[a-zA-Z0-9_-]{1,64}$`), and the usage ledger names the routed model with source `agent`.
// (c) Fallback (cycle 7b): `KUBECLAW_MODEL_FALLBACKS=fake-down=fake-openai`. fake-llm answers the model `fake-down` 503 on every route, so a run
// on a profile of that model retries it, hops to `fake-openai` and finishes there; the ledger names the served model. A 400 is final (no hop),
// and a run task starting with `FAIL_STATUS:503` (stateless: the fallback sees it too) exhausts the chain and fails the run.
// (b) A profile on a model that is neither the coordinator's, in the allow-list nor routed is refused at put time.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` built from this branch and `--test-threads=1`.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "llmroute-user";
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "llmroute-http";
const ADMIN: &str = "llmroute-admin";
const ADMIN_PW: &str = "llmroute-admin-pw-1";
const PROFILE: &str = "route_openai";
const ROUTED_MODEL: &str = "fake-openai";
const DOWN_MODEL: &str = "fake-down";
const DOWN_PROFILE: &str = "route_down";
/// Value of `broker-credentials/anthropic-fake-key`, stamped by the broker on every `chat` request (see e2e/tests/turn.rs).
const FAKE_KEY: &str = "fake-anthropic-key-e2e";
const BUDGET: Duration = Duration::from_secs(120);

/// Deletes what this file creates, pass or fail (runs go with their conversation).
struct Cleanup;

impl Cleanup {
    fn sweep() {
        for sql in [
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM agent_profile WHERE name IN ('{PROFILE}', '{DOWN_PROFILE}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("llm_routing cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

struct Env {
    adapter: ChannelHttpProcess,
    admin: AdminSession,
    _cleanup: Cleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
    _coord_pf: PortForward,
    _credential_file: std::path::PathBuf,
}

fn env() -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    Cleanup::sweep();
    let grants = [
        "tool:kubeclaw/run_agent",
        "tool:http_get",
        "agent:route_openai",
        "agent:route_down",
    ];
    let extra = [
        "--register-tool",
        "http_get:tool-http-get:e2e:echo-passthrough",
        "--grant-tool",
        "http_get",
    ];
    let credential = seed_e2e_fixture_with_capability_and(CHANNEL, USER, &grants, &[], &extra)?;
    let credential_file = write_temp_credential("llmroute", &credential);
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        CHANNEL,
        &credential_file,
    )?;
    Ok(Env {
        adapter,
        admin,
        _cleanup: Cleanup,
        _serial: serial,
        _coord_pf: coord_pf,
        _credential_file: credential_file,
    })
}

/// Puts the profile `name` on `model` through the admin API.
fn put_profile(admin: &AdminSession, name: &str, model: &str) -> Result<Value> {
    let body = json!({
        "description": format!("e2e routed-model profile {name}"),
        "system_prompt": "Complete the task you are given, then reply with a concise report.",
        "model": model,
        "tools": ["http_get"],
        "modes": "both",
    });
    let file = std::env::temp_dir().join(format!("{name}-{}.json", std::process::id()));
    std::fs::write(&file, body.to_string()).context("writing the profile file")?;
    let path = file.to_string_lossy().to_string();
    let out = admin.json(&["agent-profile", "put", name, "--file", &path]);
    let _ = std::fs::remove_file(&file);
    out
}

fn calls_to<'a>(calls: &'a [Value], path: &str) -> Vec<&'a Value> {
    calls
        .iter()
        .filter(|c| c["path"].as_str() == Some(path))
        .collect()
}

fn has_header(call: &Value, name: &str) -> bool {
    call["headers"]
        .as_object()
        .is_some_and(|h| h.keys().any(|k| k.eq_ignore_ascii_case(name)))
}

fn any_header_value_contains(call: &Value, needle: &str) -> bool {
    call["headers"].as_object().is_some_and(|h| {
        h.values()
            .any(|v| v.as_str().unwrap_or("").contains(needle))
    })
}

#[test]
fn a_profile_on_a_routed_model_runs_a_tool_call_through_the_chat_provider() -> Result<()> {
    let env = env()?;
    let stored = put_profile(&env.admin, PROFILE, ROUTED_MODEL)?;
    ensure!(
        stored["name"] == PROFILE && stored["model"] == ROUTED_MODEL,
        "stored profile: {stored}"
    );
    let fake_pf = PortForward::start("fake-llm", 8080)?;
    let before = fake_llm_call_list(fake_pf.local_port)?.len();

    let task = r#"CALL_TOOL:http_get:{"path":"/get?m=llm-routing-7a"}"#;
    let text = format!(
        "CALL_TOOL:kubeclaw/run_agent:{}",
        json!({"profile": PROFILE, "task": task})
    );
    let reply = env
        .adapter
        .say(NATIVE_USER, &unique("lr-conv"), &text, &unique("lr-key"))?;
    ensure!(
        reply.contains("llm-routing-7a"),
        "the run's fetched marker reaches the turn's reply: {reply}"
    );

    let delta: Vec<Value> = fake_llm_call_list(fake_pf.local_port)?
        .into_iter()
        .skip(before)
        .collect();
    let chat = calls_to(&delta, "/v1/chat/completions");
    ensure!(
        chat.len() >= 2,
        "the run's tool call and its report went to the chat path: {delta:#?}"
    );
    for c in &chat {
        ensure!(
            c["model"] == ROUTED_MODEL,
            "every chat call names the routed model: {c}"
        );
        ensure!(
            any_header_value_contains(c, FAKE_KEY),
            "the broker stamped its credential: {c}"
        );
        ensure!(
            !has_header(c, "x-kubeclaw-delegation") && !any_header_value_contains(c, "eyJ"),
            "the coordinator's own token (a JWT, `eyJ...`) never reaches the upstream: {c}"
        );
    }
    ensure!(
        chat.iter()
            .any(|c| c["tools"].as_u64().is_some_and(|n| n >= 1)),
        "the run offered its tools: {chat:#?}"
    );
    ensure!(
        calls_to(&delta, "/v1/messages")
            .iter()
            .any(|c| c["model"] != ROUTED_MODEL),
        "the parent turn stayed on the Messages path: {delta:#?}"
    );

    let sql = format!(
        "SELECT count(*) FROM llm_usage WHERE model = '{ROUTED_MODEL}' AND source = 'agent'"
    );
    let rows = wait_until(
        "the routed model's agent rows in the usage ledger",
        BUDGET,
        Duration::from_millis(500),
        || Ok(Some(psql_scalar(&sql)?).filter(|n| n.parse::<u32>().is_ok_and(|n| n >= 2))),
        || format!("{:?}", psql_scalar(&sql)),
    )?;
    ensure!(rows.parse::<u32>()? >= 2, "{rows}");
    Ok(())
}

#[test]
fn a_profile_with_an_unrouted_unlisted_model_is_refused_at_put_time() -> Result<()> {
    let env = env()?;
    let err = put_profile(&env.admin, PROFILE, "not-routed")
        .expect_err("a model nobody serves must be refused");
    let msg = format!("{err:#}");
    ensure!(
        msg.contains("nor routed in KUBECLAW_MODEL_ROUTES"),
        "the refusal names the routes: {msg}"
    );
    ensure!(
        put_profile(&env.admin, PROFILE, ROUTED_MODEL).is_ok(),
        "twin: the routed model is accepted"
    );
    Ok(())
}

/// The fake-llm `/debug/calls` delta of one parent turn that runs `task` on the profile `DOWN_PROFILE`: the reply and the new calls.
fn run_down_profile(env: &Env, task: &str) -> Result<(String, Vec<Value>)> {
    let fake_pf = PortForward::start("fake-llm", 8080)?;
    let before = fake_llm_call_list(fake_pf.local_port)?.len();
    let text = format!(
        "CALL_TOOL:kubeclaw/run_agent:{}",
        json!({"profile": DOWN_PROFILE, "task": task})
    );
    let reply = env
        .adapter
        .say(NATIVE_USER, &unique("lr-conv"), &text, &unique("lr-key"))?;
    let delta = fake_llm_call_list(fake_pf.local_port)?
        .into_iter()
        .skip(before)
        .collect();
    Ok((reply, delta))
}

/// The coordinator's `/metrics` body, read through a `kubectl port-forward` to its metrics listener (inside the pod's network namespace,
/// so the metrics NetworkPolicy does not apply).
fn coordinator_metrics() -> Result<String> {
    let pf = PortForward::start_target(NAMESPACE, "deploy/coordinator", 9004)?;
    let local_port = pf.local_port;
    wait_until(
        "the coordinator's metrics listener",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || {
            Ok(
                reqwest::blocking::get(format!("http://127.0.0.1:{local_port}/metrics"))
                    .ok()
                    .filter(|r| r.status().is_success())
                    .and_then(|r| r.text().ok()),
            )
        },
        || format!("port {local_port}"),
    )
}

/// The value of `kubeclaw_llm_fallbacks_total` for the hop `DOWN_MODEL` to `ROUTED_MODEL`, summed over its reasons.
fn fallback_hops() -> Result<f64> {
    let prefix = format!(
        "kubeclaw_llm_fallbacks_total{{from_model=\"{DOWN_MODEL}\",to_model=\"{ROUTED_MODEL}\",reason="
    );
    Ok(coordinator_metrics()?
        .lines()
        .filter(|l| l.starts_with(&prefix))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum())
}

/// Calls on `path` whose model is `model`.
fn calls_of(calls: &[Value], path: &str, model: &str) -> usize {
    calls_to(calls, path)
        .iter()
        .filter(|c| c["model"] == model)
        .count()
}

fn usage_rows(model: &str) -> Result<u32> {
    let sql =
        format!("SELECT count(*) FROM llm_usage WHERE model = '{model}' AND source = 'agent'");
    Ok(psql_scalar(&sql)?.parse()?)
}

/// The database clock now, to scope `down_run_status` to the runs a test creates.
fn db_now() -> Result<String> {
    psql_scalar("SELECT clock_timestamp()")
}

/// The status of the most recent run of the profile `DOWN_PROFILE` created after `since` (`db_now()` at the test's start), once it has
/// left `running`.
fn down_run_status(since: &str) -> Result<String> {
    let sql = format!(
        "SELECT status FROM agent_run WHERE profile = '{DOWN_PROFILE}' AND created_at > '{since}' ORDER BY created_at DESC LIMIT 1"
    );
    wait_until(
        "the run on the failing primary to end",
        BUDGET,
        Duration::from_millis(500),
        || {
            Ok(Some(psql_scalar(&sql)?)
                .filter(|s| !s.is_empty() && !matches!(s.as_str(), "running" | "pending")))
        },
        || format!("{:?}", psql_scalar(&sql)),
    )
}

#[test]
fn a_run_on_a_failing_primary_is_answered_by_the_fallback_and_the_ledger_names_the_served_model(
) -> Result<()> {
    let env = env()?;
    put_profile(&env.admin, DOWN_PROFILE, DOWN_MODEL)?;
    let task = r#"CALL_TOOL:http_get:{"path":"/get?m=llm-fallback-7b"}"#;
    let hops_before = fallback_hops()?;
    let (reply, delta) = run_down_profile(&env, task)?;
    ensure!(
        reply.contains("llm-fallback-7b"),
        "the run's fetched marker reaches the turn's reply: {reply}"
    );
    let chat = calls_of(&delta, "/v1/chat/completions", ROUTED_MODEL);
    let down = calls_of(&delta, "/v1/messages", DOWN_MODEL);
    ensure!(
        chat >= 2,
        "the run's calls were answered by the fallback: {delta:#?}"
    );
    // KUBECLAW_MODEL_FALLBACK_COOLDOWN_SECS (default 30): the first call tries the primary for its 4 attempts and hops; later calls
    // skip the cooled primary straight to the fallback. A primary still cooled by an earlier test in this file is not tried at all.
    ensure!(
        down == 4 || down == 0,
        "the primary is tried for its 4 attempts at most once, then skipped while cooled ({down} primary, {chat} fallback): {delta:#?}"
    );
    ensure!(
        calls_of(&delta, "/v1/chat/completions", DOWN_MODEL) == 0,
        "no chat call names the primary: {delta:#?}"
    );
    for c in calls_to(&delta, "/v1/chat/completions") {
        ensure!(
            any_header_value_contains(c, FAKE_KEY),
            "the broker stamped its credential: {c}"
        );
        ensure!(
            !has_header(c, "x-kubeclaw-delegation") && !any_header_value_contains(c, "eyJ"),
            "the coordinator's own token never reaches the upstream: {c}"
        );
    }
    let served = wait_until(
        "the served model's agent rows in the usage ledger",
        BUDGET,
        Duration::from_millis(500),
        || Ok(Some(usage_rows(ROUTED_MODEL)?).filter(|n| *n >= 2)),
        || format!("{:?}", usage_rows(ROUTED_MODEL)),
    )?;
    ensure!(served >= 2, "{served}");
    let hops = wait_until(
        "the fallback counter to count the hops",
        BUDGET,
        Duration::from_millis(500),
        || Ok(fallback_hops().ok().filter(|n| *n >= hops_before + 1.0)),
        || format!("before {hops_before}, now {:?}", fallback_hops()),
    )?;
    ensure!(
        hops >= hops_before + chat as f64,
        "kubeclaw_llm_fallbacks_total{{from_model=\"{DOWN_MODEL}\",to_model=\"{ROUTED_MODEL}\"}} rose by one per hopped call ({hops_before} -> {hops}, {chat} fallback calls)"
    );
    ensure!(
        usage_rows(DOWN_MODEL)? == 0,
        "the ledger never names the model that did not serve"
    );
    Ok(())
}

#[test]
fn a_400_from_the_primary_is_final_and_no_fallback_is_tried() -> Result<()> {
    let env = env()?;
    let since = db_now()?;
    put_profile(&env.admin, DOWN_PROFILE, DOWN_MODEL)?;
    let served_before = usage_rows(ROUTED_MODEL)?;
    let (_reply, delta) = run_down_profile(&env, "FAIL_STATUS:400 please")?;
    ensure!(
        calls_to(&delta, "/v1/chat/completions").is_empty(),
        "no hop after a 400: {delta:#?}"
    );
    ensure!(
        calls_of(&delta, "/v1/messages", DOWN_MODEL) == 1,
        "a 400 is never retried: {delta:#?}"
    );
    let status = down_run_status(&since)?;
    ensure!(status == "failed", "the run failed: {status}");
    ensure!(
        usage_rows(ROUTED_MODEL)? == served_before,
        "the fallback model served nothing"
    );
    Ok(())
}

#[test]
fn an_exhausted_chain_fails_the_run_after_both_hops() -> Result<()> {
    let env = env()?;
    let since = db_now()?;
    put_profile(&env.admin, DOWN_PROFILE, DOWN_MODEL)?;
    // stateless: the fallback target receives the same history, so it fails too
    let (_reply, delta) = run_down_profile(&env, "FAIL_STATUS:503 please")?;
    // the primary's four attempts, or none when an earlier test in this file left it cooled (KUBECLAW_MODEL_FALLBACK_COOLDOWN_SECS)
    let down = calls_of(&delta, "/v1/messages", DOWN_MODEL);
    ensure!(
        down == 4 || down == 0,
        "the primary's four attempts or a cooled skip: {delta:#?}"
    );
    ensure!(
        calls_of(&delta, "/v1/chat/completions", ROUTED_MODEL) == 4,
        "the fallback's four attempts: {delta:#?}"
    );
    let status = down_run_status(&since)?;
    ensure!(status == "failed", "the run failed: {status}");
    Ok(())
}
