//! Tool pod small items end to end (docs/specs/2026-10-27-v2-tool-pod-small.md section 6). Vehicle: `tool-slow:e2e` with
//! `arguments.introspect`, registered as TWO workspace tools with the `echo-passthrough` credential: `podsmall`
//! (`run_as {1000, 1000}`, `shm_mib = 128`) and `podsmallctl` (default: the control). Each call carries a PNG attachment so the
//! workspace init container runs (under the declared uid for `podsmall`). Needs the images from `cd e2e && ./cluster-up.sh`.
//! The tests share one channel and run one at a time (`SERIAL`).
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "podsmall-user";
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "podsmall-http";
const IMAGE: &str = "tool-slow:e2e";
const CONFIGURED: &str = "podsmall";
const CONTROL: &str = "podsmallctl";
const MIB: u64 = 1024 * 1024;

/// A minimal valid 1x1 PNG (the same bytes `attachments.rs` sends).
const ONE_PIXEL_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

/// Resets the two tools' new columns and removes the suite's conversations, whatever the test did.
struct Restore;

impl Restore {
    fn sweep() {
        for sql in [
            format!("UPDATE tool_manifest SET run_as_uid = NULL, run_as_gid = NULL, shm_mib = NULL WHERE name IN ('{CONFIGURED}', '{CONTROL}')"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("tool_pod_small cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        Restore::sweep();
    }
}

struct Suite {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
    _restore: Restore,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Suite {
    /// Seeds the two workspace tools, then sets THIS suite's columns explicitly (NULL for the control).
    fn start(shm_mib: u32) -> Result<Self> {
        ensure_control_plane()?;
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        let restore = Restore;
        Restore::sweep();
        let credential = seed_e2e_fixture_with_workspace_tool(
            CHANNEL,
            USER,
            &[CONFIGURED, CONTROL],
            &[(CONFIGURED, IMAGE, "echo-passthrough"), (CONTROL, IMAGE, "echo-passthrough")],
            &[CONFIGURED, CONTROL],
        )?;
        psql_scalar(&format!(
            "UPDATE tool_manifest SET run_as_uid = 1000, run_as_gid = 1000, shm_mib = {shm_mib} WHERE name = '{CONFIGURED}'"
        ))?;
        let credential_file = write_temp_credential("podsmall", &credential);
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(
            &binary,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            CHANNEL,
            &credential_file,
        )?;
        Ok(Suite { adapter, _coord_pf: coord_pf, _restore: restore, _serial: serial })
    }

    /// Calls `tool` with `introspect` and a PNG attachment, and returns the `introspect` object from the model's reply.
    fn introspect(&self, tool: &str) -> Result<Value> {
        let args = json!({"introspect": true});
        let resp = reqwest::blocking::Client::new()
            .post(format!("http://{}/message", self.adapter.http_addr))
            .json(&json!({
                "user": NATIVE_USER,
                "conversation": unique("podsmall-conv"),
                "text": format!("CALL_TOOL:{tool}:{args}"),
                "idempotency_key": unique("podsmall-key"),
                "attachments": [{
                    "mime": "image/png",
                    "data_base64": base64::engine::general_purpose::STANDARD.encode(ONE_PIXEL_PNG),
                }],
            }))
            .timeout(Duration::from_secs(90))
            .send()
            .context("POST /message")?;
        ensure!(resp.status().is_success(), "channel-http returned {}", resp.status());
        let text = final_text(resp)?;
        introspect_object(&text)
    }
}

/// The `"introspect": {...}` object inside the model's reply text, whitespace-agnostic (brace matched).
fn introspect_object(text: &str) -> Result<Value> {
    let at = text.find("\"introspect\"").ok_or_else(|| anyhow!("no \"introspect\" in the reply: {text}"))?;
    let open = at + text[at..].find('{').ok_or_else(|| anyhow!("no object after \"introspect\": {text}"))?;
    let mut depth = 0usize;
    for (i, c) in text[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return serde_json::from_str(&text[open..open + i + 1]).context("the introspect object was not JSON");
                }
            }
            _ => {}
        }
    }
    Err(anyhow!("unterminated introspect object: {text}"))
}

/// The facts every Job must satisfy whatever its uid: it writes /tmp and the workspace, reads the init container's manifest
/// (one attachment), and its token reached the broker (HTTP 200 from go-httpbin through `echo-passthrough`).
fn assert_the_common_facts(i: &Value, expected_owner_uid: u64) {
    assert_eq!(i["tmp"], json!({"ok": true}), "/tmp is writable: {i}");
    assert_eq!(i["workspace"]["write"], json!({"ok": true}), "the workspace is writable by the tool's uid: {i}");
    assert_eq!(i["workspace"]["manifest"]["read"], true, "the init container's manifest is readable: {i}");
    assert_eq!(i["workspace"]["manifest"]["entries"], 1, "{i}");
    assert_eq!(
        i["workspace"]["manifest"]["owner_uid"], expected_owner_uid,
        "the init container ran as the pod's uid (it follows the pod-level securityContext): {i}"
    );
    assert_eq!(i["broker"]["status"], 200, "the token stayed readable under the declared ids and the broker accepted it: {i}");
    assert!(i["broker"]["token_len"].as_u64().unwrap_or(0) > 0, "{i}");
}

#[test]
fn a_tool_with_run_as_and_shm_mib_runs_as_that_uid_with_that_shm_and_reaches_the_broker_with_its_token() -> Result<()> {
    ensure_control_plane()?;
    let t = Suite::start(128)?;
    let i = t.introspect(CONFIGURED)?;
    assert_eq!(i["uid"], 1000, "{i}");
    assert_eq!(i["gid"], 1000, "{i}");
    let groups = i["groups"].as_array().ok_or_else(|| anyhow!("no groups: {i}"))?;
    assert!(groups.contains(&json!(1000)), "fsGroup 1000 is among the supplementary groups: {i}");
    assert!(
        !groups.contains(&json!(65532)) && i["gid"] != 65532,
        "no trace of the default 65532: fsGroup followed the declared gid (kubelet adds fsGroup as a supplementary group): {i}"
    );
    assert_eq!(i["shm_bytes"].as_u64(), Some(128 * MIB), "/dev/shm is exactly the declared size: {i}");
    assert_the_common_facts(&i, 1000);
    Ok(())
}

#[test]
fn the_default_registered_control_runs_as_65532_with_the_runtime_shm_and_the_same_successes() -> Result<()> {
    ensure_control_plane()?;
    let t = Suite::start(128)?;
    let i = t.introspect(CONTROL)?;
    assert_eq!(i["uid"], 65532, "{i}");
    assert_eq!(i["gid"], 65532, "{i}");
    assert!(
        i["groups"].as_array().is_some_and(|g| g.contains(&json!(65532))),
        "the control's fsGroup 65532 is among its groups: {i}"
    );
    let shm = i["shm_bytes"].as_u64().ok_or_else(|| anyhow!("no shm_bytes: {i}"))?;
    assert!(shm > 0 && shm <= 64 * MIB, "the runtime default /dev/shm is at most 64 MiB, got {shm}: {i}");
    assert_ne!(shm, 128 * MIB, "the control must not look like the configured tool");
    assert_the_common_facts(&i, 65532);
    Ok(())
}

/// The ceiling is the coordinator default (1024 MiB: this cluster does not set `KUBECLAW_TOOL_SHM_MAX_MIB`), so a request of 4096
/// is clamped at dispatch (unclamped storage is proved by the Task 4 admin test, not here).
#[test]
fn a_shm_mib_above_the_operator_ceiling_is_clamped_at_dispatch() -> Result<()> {
    ensure_control_plane()?;
    let env = kubectl(&[
        "-n", NAMESPACE, "get", "deployment/coordinator", "-o",
        "jsonpath={.spec.template.spec.containers[0].env[*].name}",
    ])?;
    ensure!(
        !env.split_whitespace().any(|n| n == "KUBECLAW_TOOL_SHM_MAX_MIB"),
        "PRECONDITION: this test assumes the default 1024 MiB ceiling, but the coordinator sets KUBECLAW_TOOL_SHM_MAX_MIB"
    );
    let t = Suite::start(4096)?;
    let i = t.introspect(CONFIGURED)?;
    assert_eq!(i["shm_bytes"].as_u64(), Some(1024 * MIB), "clamped to the 1024 MiB default ceiling: {i}");
    assert_eq!(i["uid"], 1000, "{i}");
    Ok(())
}
