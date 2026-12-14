// e2e/tests/support/replicas.rs
//
// Active-replica helpers for the 2-replica HA smoke tests (coordinator HA R3, reused by R4-R10). A test calls `ensure_active_replicas(n)`
// and keeps the returned guard: when it had to switch the Deployment from single mode, dropping the guard (also after a failed
// assertion) puts single mode back. Failures print and never panic.
//
use std::time::Duration;

use anyhow::{anyhow, bail, Result};

use super::{kube_context, kubectl, psql_scalar, wait_until, PortForward, NAMESPACE};

const MODE_VAR: &str = "KUBECLAW_COORDINATOR_MODE";
const ALLOW_VAR: &str = "KUBECLAW_UNSTABLE_ALLOW_ACTIVE";

/// The coordinator pods of an active deployment; dropping restores single mode when `ensure_active_replicas` changed it.
pub struct ActiveReplicas {
    pub pods: Vec<String>,
    restore_single: bool,
}

fn k(args: &[&str]) -> Result<String> {
    let mut full = vec!["-n", NAMESPACE, "--request-timeout=30s"];
    full.extend_from_slice(args);
    kubectl(&full)
}

/// Names of the coordinator pods that are Ready and not terminating.
fn ready_pods() -> Result<Vec<String>> {
    let out = k(&["get", "pods", "-l", "app=coordinator", "-o",
        "jsonpath={range .items[*]}{.metadata.name}{\"|\"}{.metadata.deletionTimestamp}{\"|\"}{.status.conditions[?(@.type==\"Ready\")].status}{\"\\n\"}{end}"])?;
    let mut pods: Vec<String> = out
        .lines()
        .filter_map(|l| {
            let mut f = l.split('|');
            let (name, deleting, ready) = (f.next()?, f.next()?, f.next()?);
            (!name.is_empty() && deleting.is_empty() && ready == "True").then(|| name.to_string())
        })
        .collect();
    pods.sort();
    Ok(pods)
}

fn all_pod_count() -> Result<usize> {
    Ok(k(&["get", "pods", "-l", "app=coordinator", "-o", "name"])?
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count())
}

fn mode_is_active() -> Result<bool> {
    let env = k(&[
        "get",
        "deployment/coordinator",
        "-o",
        &format!(
            "jsonpath={{.spec.template.spec.containers[0].env[?(@.name==\"{MODE_VAR}\")].value}}"
        ),
    ])?;
    Ok(env.trim() == "active")
}

fn alive_rows() -> Result<usize> {
    let n = psql_scalar("SELECT count(*) FROM coordinator_instance WHERE stopped_at IS NULL AND last_seen_at > now() - interval '15 seconds'")?;
    n.trim()
        .parse()
        .map_err(|e| anyhow!("alive coordinator_instance count {n:?}: {e}"))
}

fn wait_ready(n: usize) -> Result<Vec<String>> {
    wait_until(
        &format!("{n} Ready coordinator pod(s)"),
        Duration::from_secs(240),
        Duration::from_secs(2),
        || {
            let p = ready_pods()?;
            Ok((p.len() == n && all_pod_count()? == n).then_some(p))
        },
        || format!("ready {:?}, all {:?}", ready_pods(), all_pod_count()),
    )?;
    wait_until(
        &format!("{n} alive coordinator_instance row(s)"),
        Duration::from_secs(120),
        Duration::from_secs(2),
        || Ok((alive_rows()? == n).then_some(())),
        || format!("{:?}", alive_rows()),
    )?;
    ready_pods()
}

fn scale(n: u32) -> Result<()> {
    k(&[
        "scale",
        "deployment/coordinator",
        &format!("--replicas={n}"),
    ])
    .map(|_| ())
}

fn wait_no_pods() -> Result<()> {
    wait_until(
        "no coordinator pods",
        Duration::from_secs(180),
        Duration::from_secs(2),
        || Ok((all_pod_count()? == 0).then_some(())),
        || format!("{:?}", all_pod_count()),
    )
}

/// `n` Ready coordinator pods in active mode, switching the Deployment (stop, set env, scale up) when it is not already so.
pub fn ensure_active_replicas(n: u32) -> Result<ActiveReplicas> {
    let want = n as usize;
    if mode_is_active()? && ready_pods()?.len() == want && all_pod_count()? == want {
        return Ok(ActiveReplicas {
            pods: wait_ready(want)?,
            restore_single: false,
        });
    }
    let was_active = mode_is_active()?;
    // The guard exists before the first change, so a failure at any step restores single mode (idempotent).
    let mut guard = ActiveReplicas {
        pods: Vec::new(),
        restore_single: !was_active,
    };
    scale(0)?;
    wait_no_pods()?;
    k(&[
        "set",
        "env",
        "deployment/coordinator",
        &format!("{MODE_VAR}=active"),
        &format!("{ALLOW_VAR}=1"),
    ])?;
    scale(n)?;
    guard.pods = wait_ready(want)?;
    Ok(guard)
}

impl Drop for ActiveReplicas {
    fn drop(&mut self) {
        if !self.restore_single {
            return;
        }
        let run = || -> Result<()> {
            scale(0)?;
            wait_no_pods()?;
            k(&[
                "set",
                "env",
                "deployment/coordinator",
                &format!("{MODE_VAR}-"),
                &format!("{ALLOW_VAR}-"),
            ])?;
            scale(1)?;
            wait_ready(1).map(|_| ())
        };
        if let Err(e) = run() {
            eprintln!("replicas cleanup: restoring single mode failed: {e:#}");
        }
    }
}

const POLL_VAR: &str = "KUBECLAW_COORDINATOR_SIGNAL_POLL_MS";

/// Restarts the `n` coordinator pods with the signal poll set to `value` (`Some(ms)`) or unset (`None`).
fn restart_with_signal_poll(n: u32, value: Option<u64>) -> Result<Vec<String>> {
    scale(0)?;
    wait_no_pods()?;
    let arg = match value {
        Some(ms) => format!("{POLL_VAR}={ms}"),
        None => format!("{POLL_VAR}-"),
    };
    k(&["set", "env", "deployment/coordinator", &arg])?;
    scale(n)?;
    wait_ready(n as usize)
}

/// Keeps the coordinators' signal poll at a high value (a test proves a notification, not the poll, woke a waiter); dropping it
/// unsets the variable and restarts the same number of pods. Declare it AFTER the `ActiveReplicas` guard so it drops first.
pub struct SignalPoll {
    pub pods: Vec<String>,
    n: u32,
}

/// Restarts the `n` coordinator pods (already active) with `KUBECLAW_COORDINATOR_SIGNAL_POLL_MS=<ms>` (hidden test hook, 500..=10000).
pub fn set_signal_poll(n: u32, ms: u64) -> Result<SignalPoll> {
    // The guard exists before the change, so a failure at any step still unsets the variable.
    let mut guard = SignalPoll {
        pods: Vec::new(),
        n,
    };
    guard.pods = restart_with_signal_poll(n, Some(ms))?;
    Ok(guard)
}

impl Drop for SignalPoll {
    fn drop(&mut self) {
        if let Err(e) = restart_with_signal_poll(self.n, None) {
            eprintln!("replicas cleanup: unsetting {POLL_VAR} failed: {e:#}");
        }
    }
}

/// The newest live `coordinator_instance.id` of a pod (by `pod_name`), if any.
pub fn instance_of_pod(pod: &str) -> Result<Option<String>> {
    check_name(pod)?;
    let out = psql_scalar(&format!("SELECT id FROM coordinator_instance WHERE pod_name = '{pod}' AND stopped_at IS NULL ORDER BY started_at DESC LIMIT 1"))?;
    Ok((!out.trim().is_empty()).then(|| out.trim().to_string()))
}

/// The pod name of the instance that owns a turn (`turn.owner_instance` joined to `coordinator_instance`).
pub fn turn_owner_pod(turn_id: &str) -> Result<Option<String>> {
    check_name(turn_id)?;
    let out = psql_scalar(&format!("SELECT ci.pod_name FROM turn t JOIN coordinator_instance ci ON ci.id = t.owner_instance WHERE t.id = '{turn_id}'"))?;
    Ok((!out.trim().is_empty()).then(|| out.trim().to_string()))
}

/// A port-forward straight to one pod (the Service would pick either replica).
pub fn port_forward_to_pod(pod: &str, port: u16) -> Result<PortForward> {
    check_name(pod)?;
    PortForward::start_target(NAMESPACE, &format!("pod/{pod}"), port)
}

/// The runtime container id (scheme stripped) of a pod's `coordinator` container.
pub fn pod_container_id(pod: &str) -> Result<String> {
    check_name(pod)?;
    let raw = k(&[
        "get",
        "pod",
        pod,
        "-o",
        "jsonpath={.status.containerStatuses[?(@.name==\"coordinator\")].containerID}",
    ])?;
    Ok(raw
        .trim()
        .rsplit("://")
        .next()
        .unwrap_or_default()
        .to_string())
}

/// SIGKILLs a container in place, through the cluster node. The node runs docker, so `docker kill` is a SIGKILL at once;
/// `crictl stop --timeout 0` is the fallback for a containerd node. The container id is hex only (checked).
pub fn kill_container(container_id: &str) -> Result<()> {
    if container_id.is_empty() || !container_id.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("unexpected container id {container_id:?}");
    }
    let remote_cmd =
        format!("sudo docker kill {container_id} || sudo crictl stop --timeout 0 {container_id}");
    let out = std::process::Command::new("timeout")
        .args([
            "60",
            "minikube",
            "-p",
            &kube_context(),
            "ssh",
            "--",
            &remote_cmd,
        ])
        .output()?;
    if !out.status.success() {
        bail!(
            "killing the coordinator container failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// Names reach SQL and kubectl argv: only DNS-label and id characters.
fn check_name(s: &str) -> Result<()> {
    if s.is_empty()
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_')
    {
        bail!("unexpected name {s:?}");
    }
    Ok(())
}
