// e2e/tests/ha_strategy_switch.rs
//
// Coordinator HA R11 Review Focus 7: a strategy flip on a live Deployment (Recreate <-> RollingUpdate) must work in BOTH directions.
// The flip is a client-side `kubectl apply` (the operator path for `apply -k`): its three-way merge removes the `rollingUpdate` block
// it applied before, and the API server refuses a Recreate strategy that still carries one.
//
// What this file does to the cluster: both tests CREATE a scratch namespace (`kc-ha-strategy-probe-*`, never the e2e namespace),
// apply ONLY the coordinator Deployment into it (scaled to 0 so no pod starts; no cluster-scoped kind is applied), and delete the
// namespace on drop. A namespace left by a killed earlier run is deleted (waited for) before the next run creates it. The one
// remaining check, a server-side dry-run over the live coordinator Deployment, changes nothing.
//
//   * `apply_k_moves_recreate_to_rolling_and_back_server_side`: manifests -> manifests-ha -> manifests in the scratch namespace, with
//     the strategy asserted after each step (independent of the profile the cluster runs), plus the live dry-run.
//   * `kubectl_three_way_merge_of_the_chart_ha_renders_flips_the_strategy_both_ways`: the chart's coordinator Deployment rendered with
//     `coordinator.ha.enabled` true, false, true, applied with kubectl. This is NOT a real `helm upgrade` (the chart renders
//     cluster-scoped RBAC, so none is run). Helm's own release-diff merge is reasoned, not cluster-proven: the non-ha render has no
//     `rollingUpdate` key, so helm's old -> new patch deletes it (pinned offline by the same test's render check).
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
        .args([
            "apply",
            "--dry-run=server",
            "-n",
            namespace,
            "-f",
            "-",
            "-o",
            "json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning kubectl")?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("no stdin"))?
        .write_all(doc.to_string().as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "server-side dry-run was refused: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn strategy_type(dep: &Value) -> &str {
    dep["spec"]["strategy"]["type"].as_str().unwrap_or("")
}

/// The strategy the server stored must be the rendered one: Recreate carries no `rollingUpdate`, RollingUpdate is surge 1, unavailable 0.
fn assert_strategy(stored: &Value, want: &str) {
    let strategy = &stored["spec"]["strategy"];
    assert_eq!(strategy_type(stored), want, "stored strategy: {strategy}");
    if want == "Recreate" {
        assert!(
            strategy["rollingUpdate"].is_null(),
            "a Recreate strategy kept its rollingUpdate block: {strategy}"
        );
    } else {
        let ru = &strategy["rollingUpdate"];
        assert_eq!(
            ru["maxSurge"].to_string().trim_matches('"'),
            "1",
            "{strategy}"
        );
        assert_eq!(
            ru["maxUnavailable"].to_string().trim_matches('"'),
            "0",
            "{strategy}"
        );
    }
}

/// A scratch namespace: any leftover of a killed run is deleted (and waited for) first, then it is created; dropped, it is deleted.
struct Scratch(&'static str);

impl Scratch {
    fn create(name: &'static str) -> Result<Scratch> {
        kubectl(&[
            "delete",
            "namespace",
            name,
            "--ignore-not-found",
            "--wait=true",
            "--timeout=180s",
        ])?;
        kubectl(&["create", "namespace", name])?;
        Ok(Scratch(name))
    }

    /// Client-side `kubectl apply` of the coordinator Deployment into the namespace (scaled to 0), then the stored object.
    fn apply_coordinator(&self, dep: &Value) -> Result<Value> {
        let mut dep = dep.clone();
        dep["metadata"]["namespace"] = Value::from(self.0);
        dep["spec"]["replicas"] = Value::from(0);
        kubectl_apply_in(self.0, &serde_json::to_string(&dep)?)?;
        Ok(serde_json::from_str(&kubectl(&[
            "get",
            "deployment/coordinator",
            "-n",
            self.0,
            "-o",
            "json",
        ])?)?)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = kubectl_cmd()
            .args([
                "delete",
                "namespace",
                self.0,
                "--ignore-not-found",
                "--wait=false",
            ])
            .output();
    }
}

#[test]
fn apply_k_moves_recreate_to_rolling_and_back_server_side() -> Result<()> {
    let scratch = Scratch::create("kc-ha-strategy-probe-kustomize")?;
    let single = coordinator_deployment(&kustomize("e2e/manifests"))?;
    let ha = coordinator_deployment(&kustomize("e2e/manifests-ha"))?;
    for (step, dep, want) in [
        ("manifests", &single, "Recreate"),
        ("manifests-ha", &ha, "RollingUpdate"),
        ("manifests again", &single, "Recreate"),
    ] {
        let stored = scratch
            .apply_coordinator(dep)
            .with_context(|| format!("apply of {step}"))?;
        assert_strategy(&stored, want);
    }
    // Extra: the same flip as a server-side dry-run over whatever the live coordinator Deployment is.
    for (dep, want) in [(&single, "Recreate"), (&ha, "RollingUpdate")] {
        assert_strategy(&server_dry_run(NAMESPACE, dep)?, want);
    }
    Ok(())
}

fn render_chart(ns: &str, ha_enabled: bool) -> Result<String> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()?;
    let out = std::process::Command::new("helm")
        .args([
            "template",
            "kubeclaw",
            "charts/kubeclaw",
            "-n",
            ns,
            "--show-only",
            "templates/deployments.yaml",
        ])
        .args(["--set", &format!("coordinator.ha.enabled={ha_enabled}")])
        .current_dir(&root)
        .output()
        .context("spawning helm")?;
    if !out.status.success() {
        bail!(
            "helm template (ha.enabled={ha_enabled}) failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8(out.stdout)?)
}

#[test]
fn kubectl_three_way_merge_of_the_chart_ha_renders_flips_the_strategy_both_ways() -> Result<()> {
    const NS: &str = "kc-ha-strategy-probe-chart";
    let scratch = Scratch::create(NS)?;
    for (enabled, want) in [
        (true, "RollingUpdate"),
        (false, "Recreate"),
        (true, "RollingUpdate"),
    ] {
        let dep = coordinator_deployment(&render_chart(NS, enabled)?)?;
        if !enabled {
            // What helm's own old -> new patch relies on: the non-ha render has no rollingUpdate key at all.
            assert!(
                dep["spec"]["strategy"]["rollingUpdate"].is_null(),
                "{}",
                dep["spec"]["strategy"]
            );
        }
        assert_strategy(
            &server_dry_run(NS, &dep).with_context(|| format!("ha.enabled={enabled}"))?,
            want,
        );
        let stored = scratch
            .apply_coordinator(&dep)
            .with_context(|| format!("apply of ha.enabled={enabled}"))?;
        assert_strategy(&stored, want);
    }
    Ok(())
}
