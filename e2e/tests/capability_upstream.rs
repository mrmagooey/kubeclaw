//! Capability `upstream` end to end (docs/specs/2026-11-09-v2-capability-upstream.md section 7): `fake-upstream-mcp` (a server that
//! knows only a static bearer) runs as its own Deployment; the catalog Host entry `mcp-static` carries that bearer as its
//! `credential_ref`. Proved here: a real turn calls the server through the broker and the server sees exactly its own credential and
//! no KubeClaw header; the same server registered WITHOUT `upstream` refuses the KubeClaw token (401) and the model gets no tool
//! output; a PUT with a non-cluster endpoint returns the warning.
//!
//! PRECONDITION: `cluster-up.sh` (or a kustomize re-apply) must have applied the `mcp-static` catalog entry and the broker egress clause
//! from e2e/manifests, and the coordinator AND broker must have been restarted since (the coordinator loads the catalog at start for PUT
//! validation). Without them the first PUT is a 400 `upstream credential mcp-static is not in the broker catalog`.
mod support;

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const UPSTREAM_TOKEN: &str = "e2e-mcp-static-key-c2a";
const ENDPOINT: &str = "http://upstream-mcp.kubeclaw-e2e.svc.cluster.local:9090/mcp";
const DIGEST: &str = "9f2c7a41d83b5e60a1c4f7298be3d05617a4c8e2f90b3d6a5e7184c0d2b9f36e";
const ROUTED: &str = "upstreamkey";
const BARE: &str = "upstreambare";
const WARN: &str = "upstreamwarn";
const ADMIN: &str = "up-admin";
const ADMIN_PW: &str = "up-admin-password-1";
const CHANNEL: &str = "http-e2e-up";
const USER: &str = "up-user";

/// The fixture's Secret, the broker credential, the broker restart and the Deployment: once per run.
fn fixture_ready() -> Result<()> {
    static READY: OnceLock<Result<(), String>> = OnceLock::new();
    READY
        .get_or_init(|| {
            (|| -> Result<()> {
                let secret = format!(
                    "apiVersion: v1\nkind: Secret\nmetadata:\n  name: upstream-mcp-token\n  namespace: {NAMESPACE}\nstringData:\n  token: {UPSTREAM_TOKEN}\n"
                );
                kubectl_apply_in(NAMESPACE, &secret)?;
                patch_secret_string("broker-credentials", "mcp-static-token", UPSTREAM_TOKEN)
                    .context("seeding mcp-static-token into broker-credentials")?;
                restart_deployment_and_wait_stable("broker", "app=broker")
                    .context("restarting the broker after seeding mcp-static-token")?;
                kubectl_apply_in(NAMESPACE, include_str!("../manifests/upstream-mcp.yaml"))?;
                kubectl(&["-n", NAMESPACE, "rollout", "status", "deployment/upstream-mcp", "--timeout=180s"])?;
                Ok(())
            })()
            .map_err(|e| format!("{e:#}"))
        })
        .clone()
        .map_err(|e| anyhow::anyhow!(e))
}

/// Field order is drop order: `_registered` must drop BEFORE `admin` (whose port-forward the deregistration goes through).
struct Env {
    _registered: Registered,
    admin: AdminSession,
    credential: String,
    _serial: std::sync::MutexGuard<'static, ()>,
}

/// Deregisters this test's capabilities on drop, checking the admin CLI exit status (a stale registration whose pod is gone trips
/// the breaker for the next run).
struct Registered {
    binary: std::path::PathBuf,
    addr: String,
    token: String,
}

impl Drop for Registered {
    fn drop(&mut self) {
        for name in [ROUTED, BARE, WARN] {
            let args = ["registry", "delete", "capability", "--name", name, "--token", self.token.as_str()];
            match run_admin_cli(&self.binary, &self.addr, &args, None) {
                Ok((true, _, _)) => {}
                // A name that was never registered is "not found": the CLI exits non-zero; only a transport failure matters here.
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

fn env() -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    fixture_ready()?;
    let credential = seed_e2e_fixture_with_capability_and(
        CHANNEL,
        USER,
        &[&format!("capability:{ROUTED}"), &format!("capability:{BARE}")],
        &[],
        &[],
    )?;
    let registered = Registered { binary: admin.binary.clone(), addr: admin.addr.clone(), token: admin.token.clone() };
    Ok(Env { admin, credential, _registered: registered, _serial: serial })
}

fn manifest(name: &str, endpoint: &str, upstream: Option<Value>) -> Value {
    let mut m = json!({
        "name": name, "image": format!("registry.example/{name}@sha256:{DIGEST}"),
        "endpoint": endpoint, "credentials": [], "hooks": []
    });
    if let Some(u) = upstream {
        m["upstream"] = u;
    }
    m
}

/// PUT through the registry REST API: (status, body).
fn put(env: &Env, name: &str, body: &Value) -> Result<(u16, Value)> {
    let r = reqwest::blocking::Client::new()
        .put(format!("{}/admin/registry/capabilities/{name}", env.admin.addr))
        .bearer_auth(&env.admin.token)
        .json(body)
        .timeout(Duration::from_secs(30))
        .send()
        .with_context(|| format!("PUT {name}"))?;
    let status = r.status().as_u16();
    let text = r.text().context("PUT body")?;
    Ok((status, serde_json::from_str(&text).unwrap_or(Value::String(text))))
}

fn health_of(env: &Env, name: &str) -> Result<Value> {
    env.admin.json(&["registry", "get", "capability", "--name", name])
}

/// The tool listing is hidden while a capability is `unreachable`; wait for the prober to see the new registration healthy.
fn wait_healthy(env: &Env, name: &str) -> Result<()> {
    wait_until(
        "health.status == \"healthy\"",
        Duration::from_secs(90),
        Duration::from_secs(3),
        || Ok((health_of(env, name)?["health"]["status"] == "healthy").then_some(())),
        || format!("{:?}", health_of(env, name)),
    )
}

/// One turn through a locally-run channel-http adapter, sent as the native user `e2e-user`, whose model calls `<cap>__whoami`.
/// Returns the final event's text and the final event itself for assertion messages.
fn drive_turn(env: &Env, cap: &str, tag: &str) -> Result<(String, Value)> {
    let cred_file = write_temp_credential(&format!("up-{tag}"), &env.credential);
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(&channel_http_binary()?, &format!("http://127.0.0.1:{}", pf.local_port), CHANNEL, &cred_file)?;
    let n = unique(tag);
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&json!({"user": "e2e-user", "conversation": format!("conv-{n}"), "text": format!("CALL_TOOL:{cap}__whoami:{{}}"), "idempotency_key": format!("turn-{n}")}))
        .timeout(Duration::from_secs(90))
        .send()
        .context("POST /message")?;
    let body = resp.text().context("SSE body")?;
    let done = parse_sse_events(&body).into_iter().last().with_context(|| format!("no SSE events: {body}"))?;
    let text = done["text"].as_str().unwrap_or_default().to_string();
    Ok((text, done))
}

#[test]
fn a_turn_calls_a_static_key_mcp_server_through_the_broker_and_the_server_sees_only_its_own_key() -> Result<()> {
    let env = env()?;
    let (s, body) = put(&env, ROUTED, &manifest(ROUTED, ENDPOINT, Some(json!({"credential": "mcp-static"}))))?;
    ensure!(s == 200 || s == 201, "PUT {ROUTED}: {s} {body}");
    ensure!(body["upstream"] == json!({"credential": "mcp-static"}), "the PUT response echoes upstream: {body}");
    wait_healthy(&env, ROUTED)?;
    let (text, last) = drive_turn(&env, ROUTED, "routed")?;
    ensure!(
        text.contains(&format!("upstream_auth=Bearer {UPSTREAM_TOKEN}")),
        "the server must see exactly its own credential; final event: {last}"
    );
    ensure!(text.contains("kubeclaw_headers=none"), "the server must see no KubeClaw header; final event: {last}");
    Ok(())
}

#[test]
fn the_same_server_registered_without_upstream_refuses_the_kubeclaw_token() -> Result<()> {
    let env = env()?;
    let (s, body) = put(&env, BARE, &manifest(BARE, ENDPOINT, None))?;
    ensure!(s == 200 || s == 201, "PUT {BARE}: {s} {body}");
    // PRIMARY assertion: the coordinator dials the server directly with the KubeClaw identity token and the server answers 401 to every
    // probe, recorded as `last_error == http_401`. The turn check below is secondary (a model asking for an unlisted tool proves little).
    wait_until(
        "last_error == http_401",
        Duration::from_secs(90),
        Duration::from_secs(3),
        || Ok((health_of(&env, BARE)?["health"]["last_error"] == "http_401").then_some(())),
        || format!("{:?}", health_of(&env, BARE)),
    )?;
    let (text, last) = drive_turn(&env, BARE, "bare")?;
    ensure!(!text.contains("upstream_auth="), "the server must never have answered whoami; final event: {last}");
    Ok(())
}

#[test]
fn a_non_cluster_endpoint_put_returns_the_warning_and_a_mismatched_upstream_is_refused() -> Result<()> {
    let env = env()?;
    let (s, body) = put(&env, WARN, &manifest(WARN, "https://mcp.example.test/mcp", None))?;
    ensure!(s == 200 || s == 201, "PUT {WARN}: {s} {body}");
    ensure!(
        body["warnings"].to_string().contains("endpoint host mcp.example.test is not a cluster service name: the KubeClaw identity token for this capability is sent to it; register a third-party server with upstream"),
        "expected the warning: {body}"
    );
    let (s, body) = put(&env, WARN, &manifest(WARN, "https://mcp.example.test/mcp", Some(json!({"credential": "mcp-static"}))))?;
    ensure!(s == 400, "a mismatched endpoint must be refused: {s} {body}");
    ensure!(body["code"] == "invalid_manifest", "{body}");
    ensure!(body["message"].as_str().unwrap_or_default().contains("does not match upstream credential mcp-static"), "{body}");
    Ok(())
}
