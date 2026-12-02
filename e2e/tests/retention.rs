//! e2e for retention (docs/specs/2026-11-29-v2-retention.md): the always-on `retention` loop is running and the
//! `kubeclaw_retention_deleted_total` counter family is exposed with its ten series (the nine store classes
//! and `conversation`). The deletion behaviour itself is covered by
//! the store and coordinator integration tests (no cluster); here the real coordinator is only scraped.
//!
//! Scrapes with the in-cluster labelled-pod approach of runtime_visibility.rs and metrics_endpoint.rs, so it needs a
//! NetworkPolicy-enforcing cluster (the e2e Cilium profile). Like those files it applies the NetworkPolicy named
//! `coordinator-metrics-ingress` in the kubeclaw namespace and removes it with a drop guard, so it must not run at the same time as
//! runtime_visibility.rs or metrics_endpoint.rs against ONE cluster (the gate runs cluster files serially). Run with `--test-threads=1`.
mod support;

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde_json::json;
use support::*;

const POLICY: &str = "coordinator-metrics-ingress";
const LABEL: &str = "kubeclaw.io/metrics-scraper";
const IMAGE: &str = "curlimages/curl:8.10.1";
const CLASSES: &[&str] = &[
    "audit",
    "lifecycle_outbox",
    "task_event_outbox",
    "task_result",
    "agent_run",
    "turn",
    "usage",
    "usage_daily",
    "blob",
    "conversation",
];

struct NamespaceGuard(String);
impl Drop for NamespaceGuard {
    fn drop(&mut self) {
        let _ = kubectl_cmd()
            .args([
                "delete",
                "namespace",
                &self.0,
                "--ignore-not-found",
                "--wait=false",
            ])
            .output();
    }
}

struct PolicyGuard;
impl PolicyGuard {
    fn remove() {
        let _ = kubectl_cmd()
            .args([
                "-n",
                NAMESPACE,
                "delete",
                "networkpolicy",
                POLICY,
                "--ignore-not-found",
                "--wait=true",
                "--timeout=30s",
            ])
            .output();
    }
}
impl Drop for PolicyGuard {
    fn drop(&mut self) {
        PolicyGuard::remove();
    }
}

/// Runs a labelled curl pod in `ns` and returns its log (`HTTP=<code>` first, then the body). The pod always exits 0.
fn scrape_once(ns: &str, name: &str, ip: &str) -> Result<String> {
    let script = format!(
        "code=$(curl -s --max-time 5 -o /tmp/body -w '%{{http_code}}' http://{ip}:9004/metrics); echo \"HTTP=$code\"; cat /tmp/body 2>/dev/null; exit 0"
    );
    let pod = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {"name": name, "namespace": ns, "labels": {"app": "ret-probe", LABEL: "true"}},
        "spec": {
            "restartPolicy": "Never", "automountServiceAccountToken": false, "activeDeadlineSeconds": 120,
            "securityContext": {"runAsNonRoot": true, "runAsUser": 100, "seccompProfile": {"type": "RuntimeDefault"}},
            "containers": [{
                "name": "probe", "image": IMAGE, "imagePullPolicy": "IfNotPresent",
                "securityContext": {"allowPrivilegeEscalation": false, "capabilities": {"drop": ["ALL"]}},
                "command": ["/bin/sh", "-c", script],
            }],
        },
    });
    kubectl_apply_in(ns, &pod.to_string())?;
    let phase = wait_until(
        &format!("probe pod {ns}/{name}"),
        Duration::from_secs(180),
        Duration::from_secs(2),
        || {
            let p = kubectl(&[
                "-n",
                ns,
                "get",
                "pod",
                name,
                "-o",
                "jsonpath={.status.phase}",
            ])?;
            Ok(match p.trim() {
                "Succeeded" | "Failed" => Some(p.trim().to_string()),
                _ => None,
            })
        },
        || kubectl(&["-n", ns, "get", "pod", name, "-o", "wide"]).unwrap_or_default(),
    )?;
    let logs = kubectl(&["-n", ns, "logs", name])?;
    if phase != "Succeeded" {
        bail!("probe pod {ns}/{name} ended {phase}: {logs}");
    }
    Ok(logs)
}

/// Polls fresh labelled scrapers until one gets 200 (the CNI needs a moment to program a new policy), up to 60 s.
fn scrape_until_ok(ns: &str, ip: &str) -> Result<String> {
    let started = std::time::Instant::now();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let logs = scrape_once(ns, &format!("ret-scrape-{attempt}"), ip)?;
        if logs.contains("HTTP=200") {
            return Ok(logs);
        }
        if started.elapsed() >= Duration::from_secs(60) {
            bail!("labelled scraper never got 200 from {ip}:9004 within 60 s ({attempt} attempts); last: {logs}");
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

fn policy_document() -> Result<String> {
    let all = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../deploy/components/metrics/networkpolicy.yaml"),
    )?;
    all.split("\n---\n")
        .find(|d| {
            d.contains(&format!("\n  name: {POLICY}\n"))
                || d.starts_with(&format!("name: {POLICY}\n"))
        })
        .map(|d| d.to_string())
        .ok_or_else(|| {
            anyhow!("{POLICY} not found in deploy/components/metrics/networkpolicy.yaml")
        })
}

#[test]
fn retention_loop_is_running_and_exposes_its_counters() -> Result<()> {
    ensure_control_plane()?;
    PolicyGuard::remove();
    let _policy = PolicyGuard;

    let ip = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "pod",
        "-l",
        "app=coordinator",
        "-o",
        "jsonpath={.items[0].status.podIP}",
    ])?;
    let ip = ip.trim().to_string();
    if ip.is_empty() {
        bail!("coordinator pod has no IP");
    }
    let ns = format!("{}-scrape", unique("ret").replace('_', "-"));
    kubectl_apply(&json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": ns, "labels": {LABEL: "true"}}}).to_string())?;
    let _g = NamespaceGuard(ns.clone());
    kubectl_apply_in(NAMESPACE, &policy_document()?)?;
    let body = scrape_until_ok(&ns, &ip)?;

    assert!(
        body.lines()
            .any(|l| l == "kubeclaw_loop_running{loop=\"retention\"} 1"),
        "`kubeclaw_loop_running{{loop=\"retention\"}}` must be 1: {body}"
    );
    assert!(
        body.lines()
            .any(|l| l == "# TYPE kubeclaw_retention_deleted_total counter"),
        "the retention counter family must be declared: {body}"
    );
    for class in CLASSES {
        let prefix = format!("kubeclaw_retention_deleted_total{{class=\"{class}\"}} ");
        assert!(
            body.lines().any(|l| l.starts_with(&prefix)),
            "no `{prefix}` series: {body}"
        );
    }
    Ok(())
}
