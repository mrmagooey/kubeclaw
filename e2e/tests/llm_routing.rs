// e2e/tests/llm_routing.rs
//
// Multiple LLM providers, routing (docs/specs/2026-12-02-v2-multi-llm.md, cycle 7a). The e2e coordinator declares the second provider
// `openai=openai_chat:chat` (the broker catalog entry `chat`, fake-llm's `/v1/chat/completions`) and routes the model `fake-openai` to it
// (`KUBECLAW_LLM_PROVIDERS` / `KUBECLAW_MODEL_ROUTES` in e2e/manifests/kustomization.yaml). No other test uses that model, so every
// other suite sees no change.
//
// (a) An agent profile on `fake-openai` runs a tool call through the Chat Completions path: the parent turn (the default model) is on
// `/v1/messages`, the run's two model calls (the tool call, then the report) are on `/v1/chat/completions`, the broker stamped its
// credential on them and never forwarded the coordinator's own token, fake-llm accepted the encoded tool names (it answers 400 to a name
// outside `^[a-zA-Z0-9_-]{1,64}$`), and the usage ledger names the routed model with source `agent`.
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
/// Value of `broker-credentials/anthropic-fake-key`, stamped by the broker on every `chat` request (see e2e/tests/turn.rs).
const FAKE_KEY: &str = "fake-anthropic-key-e2e";
const BUDGET: Duration = Duration::from_secs(120);

/// Deletes what this file creates, pass or fail (runs go with their conversation).
struct Cleanup;

impl Cleanup {
    fn sweep() {
        for sql in [
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM agent_profile WHERE name = '{PROFILE}'"),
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
