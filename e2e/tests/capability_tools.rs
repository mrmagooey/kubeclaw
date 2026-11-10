//! Capability `tools` end to end (docs/specs/2026-11-09-v2-capability-tools.md section 10): capability-echo registered as `echo` under
//! a tool policy. After every PUT the test polls the admin tools endpoint (bounded, 90 s, never a fixed sleep: this also absorbs the
//! first-probe health-row race) until the prober has recorded the surface. fake-llm's `/debug/calls` records no tools array, so the
//! model-visible list is asserted through the gateway `/mcp` `tools/list` (the same admission seam the turn uses; the turn-side list is
//! pinned at integration level in crates/coordinator/tests/capability_tool_policy.rs).
//! The vehicle is registered as `echo` (not a private name) because it verifies the identity token's `aud` against its own
//! `KUBECLAW_CAPABILITY_NAME=echo`; a differently named registration is refused with InvalidAudience.
//!
//! PRECONDITION: `cluster-up.sh` with the coordinator, broker and capability-echo images built from this branch.
mod support;

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const ECHO: &str = "echo";
const CALLER: &str = "ct_caller";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const ADMIN: &str = "ct-admin";
const ADMIN_PW: &str = "ct-admin-password-1";
const ROLE: &str = "ct-svc-echo";

struct Env {
    admin: AdminSession,
    broker_pf: PortForward,
    token: String,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Drop for Env {
    fn drop(&mut self) {
        for name in [CALLER, ECHO] {
            let args = ["registry", "delete", "capability", "--name", name, "--token", self.admin.token.as_str()];
            match run_admin_cli(&self.admin.binary, &self.admin.addr, &args, None) {
                Ok((true, _, _)) => {}
                Ok((false, _, err)) if err.contains("404") || err.contains("no capability named") => {}
                other => {
                    eprintln!("deregistering {name} failed: {other:?}");
                    if !std::thread::panicking() {
                        panic!("deregistering capability {name} failed: {other:?}");
                    }
                }
            }
        }
    }
}

fn echo_ready() -> Result<()> {
    static READY: OnceLock<Result<(), String>> = OnceLock::new();
    READY
        .get_or_init(|| {
            if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
                return Err("HARNESS_BROKEN: deployment/capability-echo never became Ready".to_string());
            }
            Ok(())
        })
        .clone()
        .map_err(|e| anyhow::anyhow!(e))
}

fn cli(admin: &AdminSession, args: &[&str]) -> Result<String> {
    let mut full: Vec<&str> = args.to_vec();
    full.extend(["--token", &admin.token]);
    let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &full, None)?;
    ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
    Ok(out)
}

fn write_tmp(name: &str, body: &Value) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("kubeclaw-e2e-ct-{name}-{}", std::process::id()));
    std::fs::write(&p, body.to_string()).expect("writing a temp manifest");
    p
}

fn env() -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    echo_ready()?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let broker_pf = PortForward::start("broker", 8443)?;
    // The guard exists before the first PUT so a failure mid-setup still deregisters `ct_caller` and `echo`.
    let mut env = Env { admin, broker_pf, token: String::new(), _serial: serial };
    let admin = &env.admin;
    // `echo` first: a PUT whose `uses.capabilities` names an unregistered capability is a 400.
    let (s, body) = put_echo_raw(admin, None)?;
    ensure!(s == 200 || s == 201, "PUT echo: {s} {body}");
    // The caller capability declares it uses `echo`, so its service token may list it through the gateway `/mcp`.
    let caller = write_tmp("caller", &json!({
        "name": CALLER, "image": format!("ghcr.io/kubeclaw/ct-caller@sha256:{DIGEST}"),
        "endpoint": "http://ct-caller.kubeclaw-e2e.svc.cluster.local:8080/mcp", "credentials": [], "hooks": [],
        "uses": {"capabilities": [ECHO]}
    }));
    cli(admin, &["registry", "put", "capability", "--file", caller.to_str().unwrap()])?;
    let token = mint_service_token(admin, CALLER)?;
    let role = write_tmp("role", &json!({"permissions": [{"verb": "invoke", "resource": format!("capability:{ECHO}")}]}));
    cli(admin, &["role", "put", ROLE, "--file", role.to_str().unwrap()])?;
    // `binding create` is create-only; an "already bound" failure on a re-run is fine.
    let _ = run_admin_cli(&admin.binary, &admin.addr, &["binding", "create", "--role", ROLE, "--subject-kind", "user", "--subject", &format!("svc:{CALLER}"), "--token", &admin.token], None);
    env.token = token;
    Ok(env)
}

fn put_echo(env: &Env, tools: Option<Value>) -> Result<(u16, Value)> {
    put_echo_raw(&env.admin, tools)
}

fn put_echo_raw(admin: &AdminSession, tools: Option<Value>) -> Result<(u16, Value)> {
    let mut m = json!({
        "name": ECHO, "image": format!("ghcr.io/kubeclaw/capability-echo@sha256:{DIGEST}"),
        "endpoint": ECHO_ENDPOINT, "credentials": [], "hooks": ["kubeclaw/on_turn_pre"]
    });
    if let Some(t) = tools {
        m["tools"] = t;
    }
    let r = reqwest::blocking::Client::new()
        .put(format!("{}/admin/registry/capabilities/{ECHO}", admin.addr))
        .bearer_auth(&admin.token)
        .json(&m)
        .timeout(Duration::from_secs(30))
        .send()
        .context("PUT echo")?;
    let status = r.status().as_u16();
    let text = r.text().context("PUT body")?;
    Ok((status, serde_json::from_str(&text).unwrap_or(Value::String(text))))
}

fn tools_endpoint(env: &Env) -> Result<Value> {
    let r = reqwest::blocking::Client::new()
        .get(format!("{}/admin/registry/capabilities/{ECHO}/tools", env.admin.addr))
        .bearer_auth(&env.admin.token)
        .timeout(Duration::from_secs(30))
        .send()
        .context("GET tools")?;
    ensure!(r.status().is_success(), "GET tools: {}", r.status());
    r.json::<Value>().context("tools body")
}

/// Polls the endpoint (bounded) until `pred` holds on a non-empty recorded surface.
fn wait_surface(env: &Env, what: &str, pred: impl Fn(&Value) -> bool) -> Result<Value> {
    wait_until(
        what,
        Duration::from_secs(90),
        Duration::from_secs(3),
        || {
            let v = tools_endpoint(env)?;
            Ok((!v["changed_at"].is_null() && v["tools"].as_array().is_some_and(|t| !t.is_empty()) && pred(&v)).then_some(v))
        },
        || format!("{:?}", tools_endpoint(env)),
    )
}

fn entry<'a>(surface: &'a Value, name: &str) -> Option<&'a Value> {
    surface["tools"].as_array()?.iter().find(|t| t["name"] == name)
}

fn model_visible(env: &Env) -> Result<Vec<(String, String)>> {
    let (status, text) = gateway_post_via_broker(env.broker_pf.local_port, "/mcp", &env.token, &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))?;
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    ensure!(status == 200, "tools/list: {status} {text}");
    Ok(v["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|t| (t["name"].as_str().unwrap_or("").to_string(), t["description"].as_str().unwrap_or("").to_string()))
        .collect())
}

#[test]
fn allow_hides_a_tool_from_the_model_and_the_surface_shows_why() -> Result<()> {
    let env = env()?;
    let (s, body) = put_echo(&env, None)?;
    ensure!(s == 200 || s == 201, "PUT: {s} {body}");
    let before = model_visible(&env)?;
    ensure!(before.iter().any(|(n, _)| n == "echo__rich") && before.iter().any(|(n, _)| n == "echo__echo"), "control: with no policy both are offered: {before:?}");
    let (s, body) = put_echo(&env, Some(json!({"allow": ["echo"]})))?;
    ensure!(s == 200, "PUT: {s} {body}");
    let surface = wait_surface(&env, "surface shows rich not_allowed", |v| entry(v, "rich").is_some_and(|e| e["reason"] == "not_allowed"))?;
    ensure!(entry(&surface, "echo").is_some_and(|e| e["status"] == "admitted"), "echo admitted: {surface}");
    ensure!(
        entry(&surface, "kubeclaw/on_turn_pre").is_some_and(|e| e["reason"] == "reserved_name"),
        "a hook-named tool appears as reserved_name (previously a silent drop): {surface}"
    );
    let visible = model_visible(&env)?;
    ensure!(visible.iter().any(|(n, _)| n == "echo__echo"), "echo stays offered: {visible:?}");
    ensure!(!visible.iter().any(|(n, _)| n == "echo__rich"), "rich is no longer model-visible: {visible:?}");
    Ok(())
}

#[test]
fn a_wrong_pin_drops_the_tool_and_the_endpoint_shows_the_real_sha256_which_then_admits_it() -> Result<()> {
    let env = env()?;
    let wrong = "0".repeat(64);
    let (s, body) = put_echo(&env, Some(json!({"allow": ["echo"], "pins": {"echo": wrong}})))?;
    ensure!(s == 200 || s == 201, "PUT: {s} {body}");
    let surface = wait_surface(&env, "echo pin_mismatch", |v| entry(v, "echo").is_some_and(|e| e["reason"] == "pin_mismatch"))?;
    let real = entry(&surface, "echo").unwrap()["sha256"].as_str().context("sha256")?.to_string();
    ensure!(real.len() == 64 && real != wrong, "the endpoint shows the real digest: {surface}");
    ensure!(!model_visible(&env)?.iter().any(|(n, _)| n == "echo__echo"), "a pin mismatch drops the tool");
    let (s, body) = put_echo(&env, Some(json!({"allow": ["echo"], "pins": {"echo": real}})))?;
    ensure!(s == 200, "PUT: {s} {body}");
    wait_surface(&env, "echo admitted again", |v| entry(v, "echo").is_some_and(|e| e["status"] == "admitted"))?;
    ensure!(model_visible(&env)?.iter().any(|(n, _)| n == "echo__echo"), "re-PUT with the real sha256 admits it");
    Ok(())
}

#[test]
fn a_description_override_is_what_the_model_sees_and_the_surface_keeps_the_servers_text() -> Result<()> {
    let env = env()?;
    let text = "Operator-approved echo. Repeats the text argument.";
    let (s, body) = put_echo(&env, Some(json!({"allow": ["echo"], "descriptions": {"echo": text}})))?;
    ensure!(s == 200 || s == 201, "PUT: {s} {body}");
    let surface = wait_surface(&env, "echo recorded and the override live at the gateway", |v| {
        entry(v, "echo").is_some() && model_visible(&env).is_ok_and(|l| l.iter().any(|(n, d)| n == "echo__echo" && d == text))
    })?;
    ensure!(entry(&surface, "echo").unwrap()["description"] != text, "the surface records the SERVER's description, not the override: {surface}");
    let visible = model_visible(&env)?;
    let seen = visible.iter().find(|(n, _)| n == "echo__echo").map(|(_, d)| d.as_str());
    ensure!(seen == Some(text), "the model-visible description is the override: {visible:?}");
    Ok(())
}

#[test]
fn the_admin_cli_prints_the_table_with_the_full_sha256() -> Result<()> {
    let env = env()?;
    let (s, body) = put_echo(&env, Some(json!({"allow": ["echo"]})))?;
    ensure!(s == 200 || s == 201, "PUT: {s} {body}");
    let surface = wait_surface(&env, "echo admitted and rich not_allowed", |v| {
        entry(v, "echo").is_some_and(|e| e["status"] == "admitted") && entry(v, "rich").is_some_and(|e| e["reason"] == "not_allowed")
    })?;
    let sha = entry(&surface, "echo").unwrap()["sha256"].as_str().unwrap().to_string();
    let out = cli(&env.admin, &["registry", "tools", ECHO])?;
    ensure!(out.contains("NAME") && out.contains("SHA256"), "table header: {out}");
    ensure!(out.lines().any(|l| l.starts_with("echo") && l.contains("admitted") && l.contains(&sha)), "echo row with its full sha256: {out}");
    ensure!(out.lines().any(|l| l.starts_with("rich") && l.contains("not_allowed")), "rich row: {out}");
    let (ok, _, err) = run_admin_cli(&env.admin.binary, &env.admin.addr, &["registry", "tools", "no-such-capability", "--token", &env.admin.token], None)?;
    if ok {
        bail!("an unknown capability must fail");
    }
    ensure!(err.contains("404") || err.contains("no capability named"), "{err}");
    Ok(())
}

/// `tools/call` over the real gateway path: the call-time admission (allow-list, then pin) answers with the fixed refusal bodies.
fn call_tool(env: &Env, name: &str, arguments: Value) -> Result<(u16, Value)> {
    let (status, text) = gateway_post_via_broker(env.broker_pf.local_port, "/mcp", &env.token, &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": name, "arguments": arguments}}))?;
    Ok((status, serde_json::from_str(&text).unwrap_or(Value::String(text))))
}

fn refusal(v: &Value, code: &str) -> bool {
    v["error"]["type"] == "permission_error" && v["error"]["message"].as_str().is_some_and(|m| m.starts_with(&format!("{code}:")))
}

/// Drift audit rows (`capability.tool_drift`) for `capability:echo` whose reason carries `pin`.
fn drift_rows(env: &Env, pin: &str) -> Result<usize> {
    let r = reqwest::blocking::Client::new()
        .get(format!("{}/admin/audit/authz?resource=capability:{ECHO}&limit=200", env.admin.addr))
        .bearer_auth(&env.admin.token)
        .timeout(Duration::from_secs(30))
        .send()
        .context("GET audit")?;
    ensure!(r.status().is_success(), "GET audit: {}", r.status());
    let v: Value = r.json().context("audit body")?;
    Ok(v["items"].as_array().map(|a| a.iter().filter(|row| row["reason"].as_str().is_some_and(|m| m.starts_with("capability.tool_drift tool=echo ") && m.contains(pin))).count()).unwrap_or(0))
}

#[test]
fn tools_call_is_refused_outside_allow_or_on_an_unverified_pin_and_succeeds_with_the_real_pin() -> Result<()> {
    let env = env()?;
    let (s, body) = put_echo(&env, Some(json!({"allow": ["echo"]})))?;
    ensure!(s == 200 || s == 201, "PUT: {s} {body}");
    wait_surface(&env, "rich not_allowed", |v| entry(v, "rich").is_some_and(|e| e["reason"] == "not_allowed"))?;
    let (s, v) = call_tool(&env, "echo__rich", json!({}))?;
    ensure!(s == 403 && refusal(&v, "tool_not_allowed"), "a tool outside allow: {s} {v}");
    // A pin value unique to this run, so the drift row count is not polluted by earlier runs on the shared cluster.
    let wrong = format!("{:x}{}", std::process::id(), "1".repeat(64)).chars().take(64).collect::<String>();
    let (s, body) = put_echo(&env, Some(json!({"allow": ["echo"], "pins": {"echo": wrong}})))?;
    ensure!(s == 200, "PUT: {s} {body}");
    wait_surface(&env, "echo pin_mismatch", |v| entry(v, "echo").is_some_and(|e| e["reason"] == "pin_mismatch"))?;
    let (s, v) = call_tool(&env, "echo__echo", json!({"text": "hi"}))?;
    ensure!(s == 403 && refusal(&v, "tool_pin_unverified"), "a wrong pin: {s} {v}");
    wait_until("one tool_drift audit row", Duration::from_secs(30), Duration::from_secs(2), || Ok((drift_rows(&env, &wrong)? >= 1).then_some(())), || format!("rows={:?}", drift_rows(&env, &wrong)))?;
    ensure!(drift_rows(&env, &wrong)? == 1, "exactly one capability.tool_drift row for the wrong pin");
    let real = entry(&wait_surface(&env, "echo surface", |v| entry(v, "echo").is_some())?, "echo").unwrap()["sha256"].as_str().context("sha256")?.to_string();
    let (s, body) = put_echo(&env, Some(json!({"allow": ["echo"], "pins": {"echo": real}})))?;
    ensure!(s == 200, "PUT: {s} {body}");
    wait_surface(&env, "echo admitted again", |v| entry(v, "echo").is_some_and(|e| e["status"] == "admitted"))?;
    let (s, v) = call_tool(&env, "echo__echo", json!({"text": "hi"}))?;
    ensure!(s == 200 && v["error"].is_null(), "the real pin: {s} {v}");
    Ok(())
}
