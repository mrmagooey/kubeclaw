//! #7/#11 e2e: the admin port (9002) is reachable only from pods labelled `kubeclaw.io/admin-client: "true"`
//! (deploy/base/coordinator.yaml `coordinator-gateway-ingress`), while 9001 stays open to any pod; the coordinator and
//! broker are Ready through their real health probes (httpGet), and `/healthz` answers on 9001 and 9002.
//!
//! Probe pods are plain Jobs running curl in the install namespace, the same pattern as `egress.rs`'s probe Jobs. The
//! control (a labelled pod reaching 9002 and any pod reaching 9001) is what makes the denial meaningful: a probe that
//! cannot reach anything would otherwise "prove" the policy.
mod support;

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use support::{ensure_control_plane, kubectl, kubectl_apply, kubectl_cmd};

const NAMESPACE: &str = "kubeclaw-e2e";

fn probe_job(name: &str, admin_client: bool) -> String {
    let labels = if admin_client {
        "      labels:\n        kubeclaw.io/admin-client: \"true\"\n"
    } else {
        ""
    };
    // Prints `<port>=<http code>/<curl exit>` per target; the Job itself always exits 0.
    let script = "for p in 9001 9002; do \
        code=$(curl -s -m 5 -o /dev/null -w '%{http_code}' http://coordinator:$p/healthz); \
        echo \\\"PORT_$p=$code/$?\\\"; done; true";
    format!(
        r#"apiVersion: batch/v1
kind: Job
metadata:
  name: {name}
  namespace: {NAMESPACE}
spec:
  backoffLimit: 0
  activeDeadlineSeconds: 90
  ttlSecondsAfterFinished: 300
  template:
    metadata:
{labels}    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      containers:
        - name: probe
          image: curlimages/curl:8.10.1
          command: ["/bin/sh", "-c", "{script}"]
"#
    )
}

fn delete_job(name: &str) {
    let _ = kubectl_cmd()
        .args([
            "delete",
            "job",
            name,
            "-n",
            NAMESPACE,
            "--ignore-not-found",
            "--wait=true",
            "--timeout=30s",
        ])
        .output();
}

/// Runs the probe Job to completion and returns its log.
fn run_probe(name: &str, admin_client: bool) -> Result<String> {
    delete_job(name);
    kubectl_apply(&probe_job(name, admin_client))?;
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let status = kubectl(&[
            "-n",
            NAMESPACE,
            "get",
            "job",
            name,
            "-o",
            "jsonpath={.status.succeeded}/{.status.failed}",
        ])?;
        if status.starts_with("1/") {
            break;
        }
        if status.ends_with("/1") {
            bail!("probe job {name} failed");
        }
        if Instant::now() > deadline {
            bail!("probe job {name} did not finish: {status}");
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    let logs = kubectl(&["-n", NAMESPACE, "logs", &format!("job/{name}")])?;
    delete_job(name);
    Ok(logs)
}

fn result_for(logs: &str, port: u16) -> Result<(String, i32)> {
    let line = logs
        .lines()
        .find_map(|l| l.trim().strip_prefix(&format!("PORT_{port}=")))
        .ok_or_else(|| anyhow!("HARNESS_BROKEN: no PORT_{port} line in probe logs: {logs}"))?;
    let (code, exit) = line
        .split_once('/')
        .ok_or_else(|| anyhow!("malformed probe line {line}"))?;
    Ok((code.to_string(), exit.trim().parse()?))
}

#[test]
fn coordinator_and_broker_are_ready_through_their_health_probes() -> Result<()> {
    ensure_control_plane()?;
    for (dep, kind) in [("coordinator", "httpGet"), ("broker", "httpGet")] {
        let probe = kubectl(&[
            "-n",
            NAMESPACE,
            "get",
            "deployment",
            dep,
            "-o",
            "jsonpath={.spec.template.spec.containers[0].readinessProbe}",
        ])?;
        assert!(
            probe.contains(&format!("\"{}\"", kind.to_lowercase())) || probe.contains(kind),
            "{dep} readiness probe: {probe}"
        );
        assert!(
            !probe.contains("tcpSocket"),
            "{dep} must not use a tcpSocket probe: {probe}"
        );
        let ready = kubectl(&[
            "-n",
            NAMESPACE,
            "get",
            "deployment",
            dep,
            "-o",
            "jsonpath={.status.readyReplicas}",
        ])?;
        assert_eq!(
            ready.trim(),
            "1",
            "{dep} must be Ready via its health probe"
        );
    }
    Ok(())
}

#[test]
fn only_admin_client_pods_reach_the_admin_port() -> Result<()> {
    ensure_control_plane()?;
    let labelled = run_probe("admin-port-labelled", true)?;
    let plain = run_probe("admin-port-plain", false)?;

    // Controls: the labelled pod reaches 9002 (200 "ok" from /healthz) and BOTH pods reach 9001 (still open).
    assert_eq!(
        result_for(&labelled, 9002)?,
        ("200".to_string(), 0),
        "labelled pod must reach 9002: {labelled}"
    );
    assert_eq!(
        result_for(&labelled, 9001)?,
        ("200".to_string(), 0),
        "labelled pod must reach 9001: {labelled}"
    );
    assert_eq!(
        result_for(&plain, 9001)?,
        ("200".to_string(), 0),
        "unlabelled pod must still reach 9001: {plain}"
    );

    // The point: an unlabelled pod cannot connect to 9002 (curl timeout 28, or a refused/reset connection; never a 200).
    let (code, exit) = result_for(&plain, 9002)?;
    assert_ne!(
        exit, 0,
        "unlabelled pod must not reach 9002 (got HTTP {code}): {plain}"
    );
    assert_eq!(
        code, "000",
        "no HTTP response may come back from 9002: {plain}"
    );
    Ok(())
}
