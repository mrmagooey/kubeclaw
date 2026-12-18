//! #7/#11 e2e: the admin port (9002) is reachable only from pods labelled `kubeclaw.io/admin-client: "true"`
//! (deploy/base/coordinator.yaml `coordinator-gateway-ingress`), while 9000/9001 are open only to `kubeclaw.io/workload` or `kubeclaw.io/coordinator-client` pods (#100); the coordinator and
//! broker are Ready through their real health probes (httpGet), and `/healthz` answers on 9001 and 9002.
//!
//! Probe pods are plain Jobs running curl in the install namespace, the same pattern as `egress.rs`'s probe Jobs. The
//! control (an admin-client pod reaching 9002 and a coordinator-client pod reaching 9001) is what makes the denial meaningful: a probe that
//! cannot reach anything would otherwise "prove" the policy.
mod support;

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use support::{ensure_control_plane, kubectl, kubectl_apply, kubectl_cmd};

const NAMESPACE: &str = "kubeclaw-e2e";

/// The raw script `sh -c` receives (one definition for the Job and the standing-pod exec).
/// Prints `<port>=<http code>/<curl exit>` per target; the script itself always ends with `true`.
const PROBE_SCRIPT: &str = "for p in 9000 9001 9002; do \
        code=$(curl -s -m 5 -o /dev/null -w '%{http_code}' http://coordinator:$p/healthz); \
        echo \"PORT_$p=$code/$?\"; \
        nc -z -w 3 coordinator $p; echo \"TCP_$p=$?\"; done; true";

fn probe_job(name: &str, pod_labels: &[&str]) -> String {
    let labels = if pod_labels.is_empty() {
        String::new()
    } else {
        let lines: String = pod_labels
            .iter()
            .map(|l| format!("        {l}: \"true\"\n"))
            .collect();
        format!("      labels:\n{lines}")
    };
    let script = support::yaml_dq(PROBE_SCRIPT);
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

/// Runs the probe (a standing pod, or the Job canary) and returns its output. The Job pod had the given labels each set to "true" and
/// the cluster's default DNS (no dnsPolicy), which the standing pod copies.
fn run_probe(name: &str, pod_labels: &[&str]) -> Result<String> {
    let labels: Vec<(&str, &str)> = pod_labels.iter().map(|l| (*l, "true")).collect();
    let spec = support::ProbeSpec::curl(&labels, false);
    support::probe(&spec, PROBE_SCRIPT, &[], || run_probe_job(name, pod_labels))
}

/// Runs the probe Job to completion and returns its log.
fn run_probe_job(name: &str, pod_labels: &[&str]) -> Result<String> {
    delete_job(name);
    kubectl_apply(&probe_job(name, pod_labels))?;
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

/// The probe's TCP-connect exit code to `port` (0 = the connection was accepted). Needed for 9000: it is the gRPC (h2) port,
/// so an HTTP/1 curl gets no usable response even when ALLOWED and cannot tell allowed from denied.
fn tcp_exit(logs: &str, port: u16) -> Result<i32> {
    let line = logs
        .lines()
        .find_map(|l| l.trim().strip_prefix(&format!("TCP_{port}=")))
        .ok_or_else(|| anyhow!("HARNESS_BROKEN: no TCP_{port} line in probe logs: {logs}"))?;
    Ok(line.trim().parse()?)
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
        // Every replica the Deployment asks for (one, or three on the HA profile) is Ready through that probe.
        let counts = kubectl(&[
            "-n",
            NAMESPACE,
            "get",
            "deployment",
            dep,
            "-o",
            "jsonpath={.spec.replicas}|{.status.readyReplicas}",
        ])?;
        let (want, ready) = counts.trim().split_once('|').unwrap_or((counts.trim(), ""));
        assert!(
            want.parse::<u32>().is_ok_and(|n| n >= 1),
            "{dep} spec.replicas: {counts}"
        );
        assert_eq!(ready, want, "{dep} must be Ready via its health probe (spec|ready: {counts})");
    }
    Ok(())
}

#[test]
fn only_admin_client_pods_reach_the_admin_port() -> Result<()> {
    ensure_control_plane()?;
    let labelled = run_probe("admin-port-labelled", &["kubeclaw.io/admin-client"])?;
    let client = run_probe("admin-port-client", &["kubeclaw.io/coordinator-client"])?;
    let plain = run_probe("admin-port-plain", &[])?;

    // Controls: the admin-client pod reaches 9002 (200 "ok" from /healthz) and a coordinator-client pod reaches 9001
    // (HTTP) and connects to 9000 and 9001 (TCP) -- without them a pod that reaches nothing would "prove" the denials below.
    assert_eq!(
        result_for(&labelled, 9002)?,
        ("200".to_string(), 0),
        "admin-client pod must reach 9002: {labelled}"
    );
    assert_eq!(
        result_for(&client, 9001)?,
        ("200".to_string(), 0),
        "coordinator-client pod must reach 9001: {client}"
    );
    assert_eq!(
        tcp_exit(&client, 9000)?,
        0,
        "coordinator-client pod must connect to 9000: {client}"
    );
    assert_eq!(
        tcp_exit(&client, 9001)?,
        0,
        "coordinator-client pod must connect to 9001: {client}"
    );
    // #100: neither an unlabelled pod nor an admin-client-only pod may reach 9001 (or 9000) any more.
    for (who, logs) in [("unlabelled", &plain), ("admin-client-only", &labelled)] {
        for port in [9000, 9001] {
            assert_ne!(
                tcp_exit(logs, port)?,
                0,
                "{who} pod must not connect to {port}: {logs}"
            );
        }
        let (code, exit) = result_for(logs, 9001)?;
        assert!(
            exit != 0 && code == "000",
            "{who} pod must get no HTTP response from 9001 (HTTP {code}, curl exit {exit}): {logs}"
        );
    }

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

/// Non-cluster: the Job's `sh -c` argument is exactly the raw script the standing-pod exec path sends.
#[test]
fn job_script_equals_the_exec_script() {
    let m: serde_yaml::Value = serde_yaml::from_str(&probe_job("n", &["kubeclaw.io/admin-client"])).unwrap();
    assert_eq!(m["spec"]["template"]["spec"]["containers"][0]["command"][2].as_str().unwrap(), PROBE_SCRIPT);
}
