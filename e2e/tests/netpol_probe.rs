//! #87 e2e: `deploy/reference/netpol-probe.yaml` is true on a cluster that enforces NetworkPolicy. The T1 Job must
//! succeed (every allowed probe connects, every denied probe is refused) and the control pod (no workload labels; it carries kubeclaw.io/admin-client deliberately so the coordinator admits it to 9002) must reach the
//! coordinator admin port 9002 that the T1 Job is denied -- proving the denials come from policy enforcement and not from
//! a dead network. Applies into the e2e namespace and deletes both afterwards.
mod support;

use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use support::{ensure_control_plane, kubectl, kubectl_apply, kubectl_cmd, NAMESPACE};

const JOB: &str = "kubeclaw-netpol-probe";
const CONTROL: &str = "kubeclaw-netpol-probe-control";
const CONFIGMAP: &str = "kubeclaw-netpol-probe-control";

fn cleanup() {
    for (kind, name) in [("job", JOB), ("pod", CONTROL), ("configmap", CONFIGMAP)] {
        let _ = kubectl_cmd()
            .args([
                "delete",
                kind,
                name,
                "-n",
                NAMESPACE,
                "--ignore-not-found",
                "--wait=true",
                "--timeout=30s",
            ])
            .output();
    }
}

struct Cleanup;
impl Drop for Cleanup {
    fn drop(&mut self) {
        cleanup();
    }
}

fn wait<F: Fn() -> Result<Option<bool>>>(what: &str, f: F) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(240);
    loop {
        match f()? {
            Some(true) => return Ok(()),
            Some(false) => bail!("{what} failed"),
            None => {}
        }
        if Instant::now() > deadline {
            bail!("{what} did not finish");
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

#[test]
fn netpol_probe_expected_results_hold_on_an_enforcing_cluster() -> Result<()> {
    ensure_control_plane()?;
    cleanup();
    let _guard = Cleanup;
    let manifest = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../deploy/reference/netpol-probe.yaml"),
    )?;
    // Phase 1: the control pod; phase 2: its log handed to the T1 Job (see the file header).
    let docs: Vec<&str> = manifest.split("\n---\n").collect();
    assert_eq!(docs.len(), 2, "control Pod then Job");
    kubectl_apply(docs[0])?;
    wait("control pod", || {
        let p = kubectl(&[
            "-n",
            NAMESPACE,
            "get",
            "pod",
            CONTROL,
            "-o",
            "jsonpath={.status.phase}",
        ])?;
        Ok(match p.trim() {
            "Succeeded" => Some(true),
            "Failed" => Some(false),
            _ => None,
        })
    })
    .map_err(|e| {
        let logs = kubectl(&["-n", NAMESPACE, "logs", CONTROL]).unwrap_or_default();
        anyhow::anyhow!("{e}: {logs}")
    })?;
    let control_logs = kubectl(&["-n", NAMESPACE, "logs", CONTROL])?;
    assert!(
        control_logs.contains("PASS control-coordinator-9002"),
        "{control_logs}"
    );
    // #100: the control pod (neither kubeclaw.io/workload nor kubeclaw.io/coordinator-client) must be refused on 9000 and 9001.
    // Asserted as PASS lines, not just the absence of FAIL: a SKIP (9002 unreachable) would otherwise slip through.
    // Likewise 5432 (#104): postgres-ingress admits only app=coordinator, so there is no "control reaches postgres" PASS any more.
    for name in [
        "denied-unlabelled-coordinator-9000",
        "denied-unlabelled-coordinator-9001",
        "denied-unlabelled-postgres-5432",
    ] {
        assert!(
            control_logs.lines().any(|l| l == format!("PASS {name}")),
            "control log lacks `PASS {name}`: {control_logs}"
        );
    }
    assert!(!control_logs.contains("FAIL "), "{control_logs}");
    let cm = serde_json::json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": CONFIGMAP}, "data": {"log": control_logs},
    });
    kubectl_apply(&cm.to_string())?;
    kubectl_apply(docs[1])?;

    wait("probe job", || {
        let s = kubectl(&[
            "-n",
            NAMESPACE,
            "get",
            "job",
            JOB,
            "-o",
            "jsonpath={.status.succeeded}/{.status.failed}",
        ])?;
        Ok(if s.starts_with("1/") {
            Some(true)
        } else if s.ends_with("/1") {
            Some(false)
        } else {
            None
        })
    })
    .map_err(|e| {
        let logs = kubectl(&["-n", NAMESPACE, "logs", &format!("job/{JOB}")]).unwrap_or_default();
        anyhow::anyhow!("{e}: {logs}")
    })?;
    let job_logs = kubectl(&["-n", NAMESPACE, "logs", &format!("job/{JOB}")])?;
    assert!(!job_logs.contains("FAIL "), "{job_logs}");
    assert!(job_logs.contains("SUMMARY failures=0"), "{job_logs}");
    // Every expected probe must be present and PASS. SKIP is allowed ONLY for the two external probes, and only when the
    // control itself had no internet; a probe missing from the output fails the test.
    let no_internet = control_logs.contains("SKIP control-external-ip");
    for name in [
        "broker-8443",
        "restricted-dns",
        "coordinator-9000",
        "coordinator-9001",
        "coordinator-9002",
        "coordinator-9003",
        "broker-8444",
        "postgres-5432",
        "external-ip",
        "kube-dns",
        "internet",
    ] {
        let pass = job_logs.lines().any(|l| l == format!("PASS {name}"));
        let skip = job_logs
            .lines()
            .any(|l| l.starts_with(&format!("SKIP {name} (")));
        let may_skip = no_internet && (name == "external-ip" || name == "internet");
        assert!(
            pass || (skip && may_skip),
            "probe {name} neither PASSed nor was an allowed SKIP: {job_logs}"
        );
    }
    Ok(())
}
