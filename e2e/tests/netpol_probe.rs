//! #87 e2e: `deploy/reference/netpol-probe.yaml` is true on a cluster that enforces NetworkPolicy. The T1 Job must
//! succeed (every allowed probe connects, every denied probe is refused) and the label-less control pod must reach the
//! coordinator admin port 9002 that the T1 Job is denied -- proving the denials come from policy enforcement and not from
//! a dead network. Applies into the e2e namespace and deletes both afterwards.
mod support;

use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use support::{ensure_control_plane, kubectl, kubectl_apply, kubectl_cmd, NAMESPACE};

const JOB: &str = "kubeclaw-netpol-probe";
const CONTROL: &str = "kubeclaw-netpol-probe-control";

fn cleanup() {
    for (kind, name) in [("job", JOB), ("pod", CONTROL)] {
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
    kubectl_apply(&manifest)?;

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
    assert!(job_logs.contains("PASS coordinator-9002"), "{job_logs}");
    assert!(job_logs.contains("SUMMARY failures=0"), "{job_logs}");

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
    assert!(!control_logs.contains("FAIL "), "{control_logs}");
    Ok(())
}
