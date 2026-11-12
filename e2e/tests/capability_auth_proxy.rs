//! Capability auth sidecar end to end (docs/specs/2026-10-17-v2-capability-auth-proxy.md §5, §6): an UNMODIFIED upstream
//! MCP server (`fake-upstream-mcp`, which knows only a static bearer read from a Secret) is fronted by the
//! `capability-auth-proxy` sidecar in its OWN namespace (`kubeclaw-e2e-proxy`). The real coordinator dials the sidecar,
//! which verifies the broker-signed identity token, strips it, and injects the upstream credential; the upstream never sees
//! a KubeClaw header. Proved here: a real turn reaches the upstream with exactly the upstream credential and no KubeClaw
//! headers; the health prober reaches the upstream through the sidecar; a missing or forged identity token never reaches
//! the upstream (asserted on the fixture's request log, positive control included).
//!
//! The forged-token case goes through a `kubectl port-forward`, which BYPASSES NetworkPolicy: it tests the proxy's own
//! verification, not the policy. Upstream credential rotation is NOT tested here (the kubelet's Secret sync takes ~60 s);
//! it is covered by the unit and integration tests of the crate.
mod support;

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use kubeclaw_broker::KeyRing;
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const NS: &str = "kubeclaw-e2e-proxy";
const CAP: &str = "authproxy";
const ENDPOINT: &str = "http://capability-auth-proxy.kubeclaw-e2e-proxy.svc.cluster.local:8080/mcp";
const DIGEST: &str = "9f2c7a41d83b5e60a1c4f7298be3d05617a4c8e2f90b3d6a5e7184c0d2b9f36e";
const UPSTREAM: &str = "e2e-upstream-token-115";
const ADMIN: &str = "ap-admin";
const ADMIN_PW: &str = "ap-admin-password-1";
const CHANNEL: &str = "http-e2e-ap";
const USER: &str = "ap-user";

fn manifest() -> Value {
    json!({
        "name": CAP, "image": format!("registry.example/{CAP}@sha256:{DIGEST}"),
        "endpoint": ENDPOINT, "credentials": [], "hooks": []
    })
}

fn tmp_json(name: &str, v: &Value) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-ap-{name}-{}.json",
        std::process::id()
    ));
    std::fs::write(&p, v.to_string()).expect("write temp json");
    p
}

/// The namespace, the label, the upstream Secret, the pod and the rendered reference policy: created once per run.
fn proxy_ready() -> Result<()> {
    static READY: OnceLock<Result<(), String>> = OnceLock::new();
    READY
        .get_or_init(|| {
            (|| -> Result<()> {
                let _ = kubectl(&[
                    "delete",
                    "namespace",
                    NS,
                    "--ignore-not-found",
                    "--wait=true",
                    "--timeout=120s",
                ]);
                kubectl(&["create", "namespace", NS])?;
                kubectl(&[
                    "label",
                    "namespace",
                    NS,
                    "kubeclaw.io/capability-namespace=true",
                ])?;
                kubectl(&[
                    "-n",
                    NS,
                    "create",
                    "secret",
                    "generic",
                    "upstream-token",
                    &format!("--from-literal=token={UPSTREAM}"),
                ])?;
                kubectl_apply_in(
                    NS,
                    include_str!("../manifests/capability-auth-proxy.yaml"),
                )?;
                let policy =
                    include_str!("../../deploy/reference/capability-namespace-networkpolicy.yaml")
                        .replace("KUBECLAW_NS", NAMESPACE)
                        .replace("CAPABILITY_PORT", "8080");
                kubectl_apply_in(NS, &policy)?;
                // Readiness gates on /healthz, which is 200 only once the proxy has loaded the broker's keys.
                kubectl(&[
                    "-n",
                    NS,
                    "rollout",
                    "status",
                    "deployment/capability-auth-proxy",
                    "--timeout=240s",
                ])?;
                Ok(())
            })()
            .map_err(|e| format!("{e:#}"))
        })
        .clone()
        .map_err(|e| anyhow::anyhow!(e))
}

struct Env {
    admin: AdminSession,
    credential: String,
    _serial: std::sync::MutexGuard<'static, ()>,
}

fn cli(admin: &AdminSession, args: &[&str]) -> Result<String> {
    let mut full = args.to_vec();
    full.extend(["--token", &admin.token]);
    let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &full, None)?;
    ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
    Ok(out)
}

fn env() -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    proxy_ready()?;
    let credential = seed_e2e_fixture_with_capability_and(
        CHANNEL,
        USER,
        &["capability:authproxy"],
        &[(CAP, ENDPOINT, &[])],
        &[],
    )?;
    // A put is a full replace: the registration carries the digest-pinned image and the right endpoint.
    let file = tmp_json("manifest", &manifest());
    let put = cli(
        &admin,
        &["registry", "put", "capability", "--file", file.to_str().unwrap()],
    );
    let _ = std::fs::remove_file(&file);
    put?;
    Ok(Env {
        admin,
        credential,
        _serial: serial,
    })
}

/// One turn through a locally-run channel-http adapter that makes the model call the sidecar's `whoami` tool.
fn drive_turn(env: &Env, tag: &str) -> Result<String> {
    let cred_file = write_temp_credential(&format!("ap-{tag}"), &env.credential);
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &channel_http_binary()?,
        &format!("http://127.0.0.1:{}", pf.local_port),
        CHANNEL,
        &cred_file,
    )?;
    let n = unique(tag);
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&json!({"user": "e2e-user", "conversation": format!("conv-{n}"), "text": format!("CALL_TOOL:{CAP}__whoami:{{}}"), "idempotency_key": format!("turn-{n}")}))
        .timeout(Duration::from_secs(90))
        .send()
        .context("POST /message")?;
    let body = resp.text().context("SSE body")?;
    let done = parse_sse_events(&body)
        .into_iter()
        .last()
        .with_context(|| format!("no SSE events: {body}"))?;
    Ok(done["text"].as_str().unwrap_or_default().to_string())
}

/// A JSON-RPC POST of `method` to the sidecar's /mcp through a port-forward; the HTTP status.
fn mcp_post(port: u16, bearer: Option<&str>, method: &str) -> Result<u16> {
    let mut req = reqwest::blocking::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": {}}))
        .timeout(Duration::from_secs(30));
    if let Some(b) = bearer {
        req = req.header("authorization", format!("Bearer {b}"));
    }
    Ok(req
        .send()
        .with_context(|| format!("POST {method}"))?
        .status()
        .as_u16())
}

fn upstream_log() -> Result<String> {
    kubectl(&[
        "-n",
        NS,
        "logs",
        "deployment/capability-auth-proxy",
        "-c",
        "upstream",
    ])
}

/// The capability's tools are visible to a turn only while its health is not `unreachable` (the circuit breaker). An
/// identical put does not reset health, so a registration left over from an earlier run whose pod is gone starts here
/// `unreachable` until a probe tick recovers it.
fn wait_healthy(env: &Env) -> Result<()> {
    wait_until(
        "health.status == \"healthy\"",
        Duration::from_secs(90),
        Duration::from_secs(3),
        || {
            let v = env
                .admin
                .json(&["registry", "get", "capability", "--name", CAP])?;
            Ok((v["health"]["status"] == "healthy").then_some(()))
        },
        || {
            format!(
                "{:?}",
                env.admin
                    .json(&["registry", "get", "capability", "--name", CAP])
            )
        },
    )
}

#[test]
fn a_turn_calls_an_unmodified_upstream_through_the_sidecar() -> Result<()> {
    let env = env()?;
    wait_healthy(&env)?;
    let text = drive_turn(&env, "turn")?;
    ensure!(
        text.contains(&format!("upstream_auth=Bearer {UPSTREAM}")),
        "the upstream must see exactly its own credential: {text}"
    );
    ensure!(
        text.contains("kubeclaw_headers=none"),
        "the upstream must see no KubeClaw header: {text}"
    );
    Ok(())
}

#[test]
fn the_health_prober_reaches_the_upstream_through_the_sidecar() -> Result<()> {
    let env = env()?;
    wait_healthy(&env)
}

#[test]
fn forged_and_missing_tokens_never_reach_the_upstream() -> Result<()> {
    let env = env()?;
    let _ = &env.admin;
    let pf = PortForward::start_in(NS, "capability-auth-proxy", 8080)?;
    let n = unique("fz");
    let forged_marker = format!("e2e/forged-{n}");
    let authorised_marker = format!("e2e/authorised-{n}");
    // The broker's real key is NOT the signer here: a fresh ring mints a well-formed token for the right audience.
    let forged = KeyRing::generate("forged").mint_identity(
        "ap-p",
        "ap-c",
        "ap-r",
        CAP,
        Duration::from_secs(120),
    )?;
    let s = mcp_post(pf.local_port, None, &forged_marker)?;
    ensure!(s == 401, "no token -> 401, got {s}");
    let s = mcp_post(pf.local_port, Some(&forged), &forged_marker)?;
    ensure!(s == 401, "forged token -> 401, got {s}");
    // Positive control: a token the broker's real key signed passes the proxy (the fixture answers the unknown method
    // with a JSON-RPC error, anything but 401).
    let good = shared_ring().mint_identity("ap-p", "ap-c", "ap-r", CAP, Duration::from_secs(120))?;
    let s = mcp_post(pf.local_port, Some(&good), &authorised_marker)?;
    ensure!(s != 401, "the authorised call must pass the proxy, got {s}");
    // The fixture logs every request BEFORE its bearer check; poll for the log flush.
    let log = wait_until(
        "the authorised marker in the upstream log",
        Duration::from_secs(10),
        Duration::from_secs(1),
        || {
            let l = upstream_log()?;
            Ok(l.contains(&authorised_marker).then_some(l))
        },
        || upstream_log().unwrap_or_default(),
    )?;
    ensure!(
        !log.contains(&forged_marker),
        "a refused request reached the upstream:\n{log}"
    );
    Ok(())
}

#[test]
fn zz_teardown_deletes_the_capability_and_the_namespace() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    // Deregister first: a registration whose pod is gone is probed `unreachable` and trips the breaker for the next run.
    if let Ok(admin) = admin_session(ADMIN, ADMIN_PW) {
        let _ = cli(&admin, &["registry", "delete", "capability", "--name", CAP]);
    }
    let _ = kubectl(&[
        "delete",
        "namespace",
        NS,
        "--ignore-not-found",
        "--wait=false",
    ]);
    Ok(())
}
