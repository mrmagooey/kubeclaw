//! The secret-backend and boundary-policy switches shared by the two owner files and by the init-time heal
//! (docs/specs/2026-10-27-v2-test-speed.md D10, D11). Each is idempotent: it returns without touching the cluster when the state
//! already matches, so a rollout is paid only on a real change.
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::json;

use super::device::DeviceEnv;
use super::{
    kubectl, kubectl_apply_in, psql_scalar, restart_deployment_and_wait_stable, unique,
    wait_for_rollout_stable, NAMESPACE,
};

/// The test binaries (exe file stems) that own the backend state. Their `ensure_control_plane` does NOT heal: they set what they need.
pub const BACKEND_OWNER_BINARIES: &[&str] = &["secret_backends", "capability_user_credentials"];

pub const POLICY_CM: &str = "kubeclaw-service-policy";
pub const POLICY_JSON: &str = r#"{"host_patterns":["*.acme.test"],"ports":[8443],"max_services_per_user":3,"allow_private_cidrs":["192.168.58.13/32"]}"#;

/// `secret_backends-0123456789abcdef` -> `secret_backends`: cargo appends `-<16 hex digits>` to a test binary's file name.
pub fn exe_stem_of(file_name: &str) -> &str {
    match file_name.rsplit_once('-') {
        Some((stem, hash)) if hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
            stem
        }
        _ => file_name,
    }
}

pub fn is_backend_owner(exe_stem: &str) -> bool {
    BACKEND_OWNER_BINARIES.contains(&exe_stem)
}

/// Whether the init-time housekeeping heals the default backend and policy in this binary: every binary except an owner.
pub fn should_heal(exe_stem: &str) -> bool {
    !is_backend_owner(exe_stem)
}

pub fn current_exe_stem() -> String {
    let exe = std::env::current_exe().ok();
    let name = exe
        .as_deref()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    exe_stem_of(&name).to_string()
}

fn backend_of(deployment: &str) -> Result<String> {
    Ok(kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        &format!("deployment/{deployment}"),
        "-o",
        r#"jsonpath={.spec.template.spec.containers[0].env[?(@.name=="KUBECLAW_SECRET_BACKEND")].value}"#,
    ])?
    .trim()
    .to_string())
}

/// The backend BOTH deployments run, or `None` when they disagree (a half-finished flip): the caller then re-applies.
pub fn current_backend() -> Result<Option<String>> {
    let (broker, coordinator) = (backend_of("broker")?, backend_of("coordinator")?);
    Ok((broker == coordinator).then_some(broker))
}

/// Selects `name` on BOTH deployments (the coordinator reads the backend only to refuse external references the broker could not
/// read). `after_restart` runs after the rollouts: a suite passes "refresh the admin session, await the vehicle".
pub fn ensure_backend(name: &str, after_restart: &dyn Fn() -> Result<()>) -> Result<()> {
    if current_backend()?.as_deref() == Some(name) {
        return Ok(());
    }
    for d in ["broker", "coordinator"] {
        kubectl(&[
            "-n",
            NAMESPACE,
            "set",
            "env",
            &format!("deployment/{d}"),
            &format!("KUBECLAW_SECRET_BACKEND={name}"),
        ])?;
    }
    for d in ["broker", "coordinator"] {
        wait_for_rollout_stable(
            d,
            &format!("app={d}"),
            Duration::from_secs(180),
            Duration::from_secs(90),
        )
        .with_context(|| format!("switching {d} to the {name} backend"))?;
    }
    after_restart()
}

pub fn policy_present() -> Result<bool> {
    Ok(!kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "configmap",
        POLICY_CM,
        "--ignore-not-found",
        "-o",
        "name",
    ])?
    .trim()
    .is_empty())
}

/// The policy file is read at start: creating or deleting the ConfigMap takes effect after both processes restart.
pub fn ensure_policy(present: bool, after_restart: &dyn Fn() -> Result<()>) -> Result<()> {
    if policy_present()? == present {
        return Ok(());
    }
    if present {
        let yaml = format!(
            "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: {POLICY_CM}\ndata:\n  policy.json: |\n    {POLICY_JSON}\n"
        );
        kubectl_apply_in(NAMESPACE, &yaml)?;
    } else {
        kubectl(&["-n", NAMESPACE, "delete", "configmap", POLICY_CM])?;
    }
    for d in ["coordinator", "broker"] {
        restart_deployment_and_wait_stable(d, &format!("app={d}"))?;
    }
    after_restart()
}

/// Waits until the device vehicle has re-attached to the restarted coordinator (any reply to a warm-up message will do).
pub fn await_vehicle(dev: &DeviceEnv, native_identity: &str) -> Result<()> {
    for _ in 0..18 {
        let conv = unique("conv-warm");
        let after = dev.vehicle.last_seq()?;
        let _ = dev.vehicle.post_inbound(&json!({
            "native_identity": native_identity, "conversation_ref": conv, "text": "warm-up", "kind": "direct", "message_id": unique("w")
        }));
        if dev
            .vehicle
            .wait_reply(&conv, after, Duration::from_secs(10))
            .is_ok()
        {
            return Ok(());
        }
    }
    bail!("the device vehicle never re-attached to the coordinator after its restart")
}

/// Puts both deployments back on backend `file` and the boundary policy present (what every other suite expects). No vehicle hook:
/// a non-owner binary has not attached one.
pub fn heal_default_backend() -> Result<()> {
    let nothing = || Ok(());
    match current_backend()?.as_deref() {
        Some("file") => {}
        Some(other) => eprintln!("harness heal: secret backend {other} -> file"),
        None => eprintln!("harness heal: secret backend (broker and coordinator disagree) -> file"),
    }
    ensure_backend("file", &nothing)?;
    if !policy_present()? {
        eprintln!("harness heal: boundary policy absent -> present");
    }
    ensure_policy(true, &nothing)?;
    heal_registration_policy()
}

/// A SIGKILLed or timed-out `registration_policy` run skips its Drop guard and would leave the shared install closed or gated for every
/// later file: restore open / no gate / 1000 (one idempotent statement; logs only when it changed something).
fn heal_registration_policy() -> Result<()> {
    let changed = psql_scalar(
        "WITH u AS (UPDATE registration_policy SET mode = 'open', allowed_groups = '{}', allowed_email_domains = '{}', pending_max = 1000 \
         WHERE id = 1 AND (mode <> 'open' OR cardinality(allowed_groups) > 0 OR cardinality(allowed_email_domains) > 0 OR pending_max <> 1000) \
         RETURNING 1) SELECT count(*) FROM u",
    )?;
    if changed.trim() != "0" {
        eprintln!("harness heal: registration policy was not open/ungated -> open");
    }
    Ok(())
}
