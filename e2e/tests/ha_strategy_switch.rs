// e2e/tests/ha_strategy_switch.rs
//
// Coordinator HA R11 Review Focus 7: a strategy flip on a live Deployment (Recreate <-> RollingUpdate) must work through
// `kubectl apply -k` in BOTH directions, and through `helm upgrade` toggling `coordinator.ha.enabled`. A client-side apply and helm's
// three-way merge remove the `rollingUpdate` block they applied before, so the flip is accepted; the API server refuses a Recreate
// strategy that still carries a `rollingUpdate` block, which is what these server-side dry-runs would show if it were not removed.
//
// Nothing here changes the cluster (the helm test uses a scratch namespace it deletes). The live Deployment is whichever the profile
// installed; the overlay that DIFFERS from it is the flip under test, and the other one is a no-op that must also validate. Run once
// on a single-mode profile (flips to RollingUpdate) and once on the HA profile (flips to Recreate) to cover both directions.
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it (needs `kubectl`, `helm` on PATH and the cluster).
mod support;

use std::io::Write;
use std::process::Stdio;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use support::*;

/// The `Deployment/coordinator` document of a rendered kustomization or chart, as JSON.
fn coordinator_deployment(rendered: &str) -> Result<Value> {
    for doc in rendered.split("\n---\n") {
        let v: serde_yaml::Value = serde_yaml::from_str(doc)?;
        if v["kind"] == "Deployment" && v["metadata"]["name"] == "coordinator" {
            return Ok(serde_json::to_value(&v)?);
        }
    }
    bail!("no Deployment/coordinator in the rendered output")
}

/// `kubectl apply --dry-run=server -n <ns> -f - -o json` of one JSON document; returns the object the server would store.
fn server_dry_run(namespace: &str, doc: &Value) -> Result<Value> {
    let mut child = kubectl_cmd()
        .args(["apply", "--dry-run=server", "-n", namespace, "-f", "-", "-o", "json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning kubectl")?;
    child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?.write_all(doc.to_string().as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("server-side dry-run was refused: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn strategy_type(dep: &Value) -> &str {
    dep["spec"]["strategy"]["type"].as_str().unwrap_or("")
}

/// The strategy the server would store must be the rendered one, and a Recreate must carry no `rollingUpdate` block.
fn assert_strategy(stored: &Value, want: &str) {
    assert_eq!(strategy_type(stored), want, "stored strategy: {}", stored["spec"]["strategy"]);
    if want == "Recreate" {
        assert!(stored["spec"]["strategy"]["rollingUpdate"].is_null(), "a Recreate strategy kept its rollingUpdate block: {}", stored["spec"]["strategy"]);
    }
}

#[test]
fn apply_k_moves_recreate_to_rolling_and_back_server_side() -> Result<()> {
    let live: Value = serde_json::from_str(&kubectl(&["get", "deployment/coordinator", "-n", NAMESPACE, "-o", "json"])?)?;
    eprintln!("live coordinator strategy: {}", strategy_type(&live));
    for (overlay, want) in [("e2e/manifests", "Recreate"), ("e2e/manifests-ha", "RollingUpdate")] {
        let dep = coordinator_deployment(&kustomize(overlay))?;
        let stored = server_dry_run(NAMESPACE, &dep).with_context(|| format!("apply -k {overlay} over the live {} Deployment", strategy_type(&live)))?;
        assert_strategy(&stored, want);
        if overlay.ends_with("manifests-ha") {
            assert_eq!(stored["spec"]["replicas"], 3);
        }
    }
    Ok(())
}

/// A scratch namespace for the helm dry-runs: created here, deleted on drop (it never touches the e2e namespace).
struct Scratch(&'static str);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = kubectl_cmd().args(["delete", "namespace", self.0, "--ignore-not-found", "--wait=false"]).output();
    }
}

#[test]
fn helm_upgrade_toggling_ha_validates_server_side() -> Result<()> {
    const NS: &str = "kc-ha-strategy-probe";
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").canonicalize()?;
    kubectl(&["create", "namespace", NS])?;
    let _scratch = Scratch(NS);
    for (enabled, want) in [(true, "RollingUpdate"), (false, "Recreate"), (true, "RollingUpdate")] {
        let out = std::process::Command::new("helm")
            .args(["template", "kubeclaw", "charts/kubeclaw", "-n", NS, "--show-only", "templates/deployments.yaml"])
            .args(["--set", &format!("coordinator.ha.enabled={enabled}")])
            .current_dir(&root)
            .output()
            .context("spawning helm")?;
        if !out.status.success() {
            bail!("helm template (ha.enabled={enabled}) failed: {}", String::from_utf8_lossy(&out.stderr));
        }
        let dep = coordinator_deployment(&String::from_utf8(out.stdout)?)?;
        let stored = server_dry_run(NS, &dep).with_context(|| format!("ha.enabled={enabled}"))?;
        assert_strategy(&stored, want);
        // The flip itself: the second and third renders go over a Deployment of the previous strategy.
        kubectl_apply_in(NS, &serde_json::to_string(&dep)?)?;
    }
    Ok(())
}
