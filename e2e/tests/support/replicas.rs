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
const DRAIN_VAR: &str = "KUBECLAW_COORDINATOR_DRAIN_SECONDS";
/// The replica count of the HA profile (`KUBECLAW_E2E_COORDINATOR_REPLICAS=3`, `e2e/manifests-ha`).
const HA_REPLICAS: usize = 3;
const POD_IP_VAR: &str = "KUBECLAW_POD_IP";
const INGRESS_POLICY: &str = "coordinator-gateway-ingress";
const EGRESS_POLICY: &str = "coordinator-egress";

/// The coordinator pods of an active deployment; dropping restores single mode when `ensure_active_replicas` changed it.
pub struct ActiveReplicas {
    pub pods: Vec<String>,
    restore_single: bool,
    /// What `ensure_active_replicas` added of the coordinator-peers component (the pod-IP env, the two policy rules); dropping removes it.
    added: PeerConfig,
}

/// The parts of `deploy/components/coordinator-peers` that a profile installed without the component lacks.
#[derive(Default, Clone, Copy)]
struct PeerConfig {
    pod_ip_env: bool,
    ingress_rule: bool,
    egress_rule: bool,
}

impl PeerConfig {
    fn any(self) -> bool {
        self.pod_ip_env || self.ingress_rule || self.egress_rule
    }
}

fn pod_ip_env_entry() -> serde_json::Value {
    serde_json::json!({"name": POD_IP_VAR, "valueFrom": {"fieldRef": {"fieldPath": "status.podIP"}}})
}

/// The rule the component appends: `app: coordinator` pods on the gateway and admin ports, under `from` (ingress) or `to` (egress).
fn peer_rule(direction: &str) -> serde_json::Value {
    serde_json::json!({
        direction: [{"podSelector": {"matchLabels": {"app": "coordinator"}}}],
        "ports": [{"protocol": "TCP", "port": 9002}, {"protocol": "TCP", "port": 9003}],
    })
}

fn get_json(resource: &str) -> Result<serde_json::Value> {
    Ok(serde_json::from_str(&k(&["get", resource, "-o", "json"])?)?)
}

fn json_patch(resource: &str, ops: serde_json::Value) -> Result<()> {
    k(&["patch", resource, "--type=json", "-p", &ops.to_string()]).map(|_| ())
}

/// Index of the first element of `list` equal to `want` (or whose `name` is `want`'s, for env entries).
fn position_of(
    list: Option<&serde_json::Value>,
    want: &serde_json::Value,
    by_name: bool,
) -> Option<usize> {
    list?.as_array()?.iter().position(|v| {
        if by_name {
            v["name"] == want["name"]
        } else {
            v == want
        }
    })
}

const ENV_PATH: &str = "/spec/template/spec/containers/0/env";

fn env_position() -> Result<Option<usize>> {
    let d = get_json("deployment/coordinator")?;
    Ok(position_of(d.pointer(ENV_PATH), &pod_ip_env_entry(), true))
}

fn rule_position(policy: &str, section: &str, direction: &str) -> Result<Option<usize>> {
    let p = get_json(&format!("networkpolicy/{policy}"))?;
    Ok(position_of(
        p.pointer(&format!("/spec/{section}")),
        &peer_rule(direction),
        false,
    ))
}

/// Adds what is missing of the component (the Deployment is scaled to 0), recording each part in `added` as it lands.
fn add_peer_config(added: &mut PeerConfig) -> Result<()> {
    if env_position()?.is_none() {
        json_patch(
            "deployment/coordinator",
            serde_json::json!([{"op": "add", "path": format!("{ENV_PATH}/-"), "value": pod_ip_env_entry()}]),
        )?;
        added.pod_ip_env = true;
    }
    for (policy, section, direction) in [
        (INGRESS_POLICY, "ingress", "from"),
        (EGRESS_POLICY, "egress", "to"),
    ] {
        if rule_position(policy, section, direction)?.is_some() {
            continue;
        }
        json_patch(
            &format!("networkpolicy/{policy}"),
            serde_json::json!([{"op": "add", "path": format!("/spec/{section}/-"), "value": peer_rule(direction)}]),
        )?;
        if section == "ingress" {
            added.ingress_rule = true;
        } else {
            added.egress_rule = true;
        }
    }
    Ok(())
}

/// True when the pod-IP env and both peer rules are already in place.
fn peer_config_present() -> Result<bool> {
    Ok(env_position()?.is_some()
        && rule_position(INGRESS_POLICY, "ingress", "from")?.is_some()
        && rule_position(EGRESS_POLICY, "egress", "to")?.is_some())
}

/// Removes what `add_peer_config` added; an entry already gone is skipped. Every removal is attempted; the first error is returned.
fn remove_peer_config(added: PeerConfig) -> Result<()> {
    let mut first: Result<()> = Ok(());
    let mut keep = |r: Result<()>| {
        if first.is_ok() {
            first = r;
        }
    };
    if added.pod_ip_env {
        keep(env_position().and_then(|i| match i {
            Some(i) => json_patch(
                "deployment/coordinator",
                serde_json::json!([
                    {"op": "test", "path": format!("{ENV_PATH}/{i}/name"), "value": POD_IP_VAR},
                    {"op": "remove", "path": format!("{ENV_PATH}/{i}")},
                ]),
            ),
            None => Ok(()),
        }));
    }
    for (on, policy, section, direction) in [
        (added.ingress_rule, INGRESS_POLICY, "ingress", "from"),
        (added.egress_rule, EGRESS_POLICY, "egress", "to"),
    ] {
        if on {
            keep(rule_position(policy, section, direction).and_then(|i| match i {
                Some(i) => json_patch(
                    &format!("networkpolicy/{policy}"),
                    serde_json::json!([
                        {"op": "test", "path": format!("/spec/{section}/{i}"), "value": peer_rule(direction)},
                        {"op": "remove", "path": format!("/spec/{section}/{i}")},
                    ]),
                ),
                None => Ok(()),
            }));
        }
    }
    first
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

/// True when the Deployment is the HA profile: three replicas, RollingUpdate, active mode (applied from `e2e/manifests-ha`).
fn is_ha_profile() -> Result<bool> {
    let d = get_json("deployment/coordinator")?;
    Ok(d.pointer("/spec/replicas").and_then(|v| v.as_u64()) == Some(HA_REPLICAS as u64)
        && d.pointer("/spec/strategy/type").and_then(|v| v.as_str()) == Some("RollingUpdate")
        && mode_is_active()?)
}

/// The three Ready coordinator pods of the HA profile. It never scales or restores: a profile that is not the HA one is an error that
/// names the command that makes it.
pub fn ensure_ha_profile() -> Result<Vec<String>> {
    if !is_ha_profile()? {
        bail!(
            "the coordinator Deployment is not the HA profile (3 replicas, RollingUpdate, active): make it with \
             KUBECLAW_E2E_COORDINATOR_REPLICAS=3 KUBECLAW_E2E_PROFILE=kubeclaw-e2e-2 KUBECLAW_E2E_HOST_FIXTURES=0 ./cluster-up.sh"
        );
    }
    wait_ready(HA_REPLICAS)
}

/// `n` Ready coordinator pods in active mode, switching the Deployment (stop, set env, scale up) when it is not already so.
/// A switch from single mode also sets the drain to 0 (the base grace is 30 s and a longer drain would be SIGKILLed; the HA
/// component sets grace = drain + 45 instead) and removes it on restore. On the HA profile it never scales: it returns the three pods,
/// and a caller that asked for any other count gets an error (the `replica_*` suites ask for 2 and run on the single or 2-replica profile).
pub fn ensure_active_replicas(n: u32) -> Result<ActiveReplicas> {
    if is_ha_profile()? {
        if n as usize != HA_REPLICAS {
            bail!("ensure_active_replicas({n}) on the HA profile: it has {HA_REPLICAS} replicas and is never scaled; run this suite on another profile");
        }
        return Ok(ActiveReplicas {
            pods: wait_ready(HA_REPLICAS)?,
            restore_single: false,
            added: PeerConfig::default(),
        });
    }
    let want = n as usize;
    if mode_is_active()?
        && ready_pods()?.len() == want
        && all_pod_count()? == want
        && peer_config_present()?
    {
        return Ok(ActiveReplicas {
            pods: wait_ready(want)?,
            restore_single: false,
            added: PeerConfig::default(),
        });
    }
    let was_active = mode_is_active()?;
    // The guard exists before the first change, so a failure at any step restores single mode (idempotent).
    let mut guard = ActiveReplicas {
        pods: Vec::new(),
        restore_single: !was_active,
        added: PeerConfig::default(),
    };
    scale(0)?;
    wait_no_pods()?;
    k(&[
        "set",
        "env",
        "deployment/coordinator",
        &format!("{MODE_VAR}=active"),
        &format!("{DRAIN_VAR}=0"),
    ])?;
    // Active replicas reach each other at their pod IP: a profile installed without the coordinator-peers component gets its parts here.
    // Each part is recorded in the guard right after it is added, so a failure midway still removes exactly what was added.
    add_peer_config(&mut guard.added)?;
    scale(n)?;
    guard.pods = wait_ready(want)?;
    Ok(guard)
}

impl Drop for ActiveReplicas {
    fn drop(&mut self) {
        // An already-active cluster keeps whatever peer config was added (active mode needs the pod IP); only a restore to single
        // mode removes it.
        if !self.restore_single {
            return;
        }
        let run = || -> Result<()> {
            scale(0)?;
            wait_no_pods()?;
            let mode = k(&[
                "set",
                "env",
                "deployment/coordinator",
                &format!("{MODE_VAR}-"),
                &format!("{DRAIN_VAR}-"),
            ])
            .map(|_| ());
            // Both removals are attempted before either error is reported.
            let peers = remove_peer_config(self.added);
            mode?;
            peers?;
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

/// `docker pause` / `unpause` of a container through the cluster node (a frozen process, not a dead one: its sockets stay open).
fn container_cmd(verb: &str, container_id: &str) -> Result<()> {
    if container_id.is_empty() || !container_id.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("unexpected container id {container_id:?}");
    }
    let remote_cmd = format!("sudo docker {verb} {container_id}");
    let out = std::process::Command::new("timeout")
        .args(["60", "minikube", "-p", &kube_context(), "ssh", "--", &remote_cmd])
        .output()?;
    if !out.status.success() {
        bail!(
            "docker {verb} of the coordinator container failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// Freezes a container (`docker pause`); `unpause_container` thaws it. The id is hex only (checked).
pub fn pause_container(container_id: &str) -> Result<()> {
    container_cmd("pause", container_id)
}

pub fn unpause_container(container_id: &str) -> Result<()> {
    container_cmd("unpause", container_id)
}

/// Restarts the Postgres container in place (SIGKILL through the node; the pod and its emptyDir survive, so the data stays) and waits
/// until the pod is Ready again and answers a query. Every active coordinator replica loses its connections and exits 70.
pub fn restart_postgres() -> Result<()> {
    let pod = kubectl(&["get", "pod", "-n", NAMESPACE, "-l", "app=postgres", "-o", "jsonpath={.items[0].metadata.name}"])?;
    let pod = pod.trim().to_string();
    check_name(&pod)?;
    let before = restart_count(&pod)?;
    let raw = k(&["get", "pod", &pod, "-o", "jsonpath={.status.containerStatuses[?(@.name==\"postgres\")].containerID}"])?;
    kill_container(raw.trim().rsplit("://").next().unwrap_or_default())?;
    wait_until(
        "postgres restarted and answering",
        Duration::from_secs(180),
        Duration::from_secs(2),
        || Ok((restart_count(&pod)? > before && psql_scalar("SELECT 1").is_ok_and(|v| v.trim() == "1")).then_some(())),
        || format!("restart count {:?} (was {before})", restart_count(&pod)),
    )
}

fn restart_count(pod: &str) -> Result<u32> {
    let n = k(&["get", "pod", pod, "-o", "jsonpath={.status.containerStatuses[?(@.name==\"postgres\")].restartCount}"])?;
    n.trim().parse().map_err(|e| anyhow!("postgres restart count {n:?}: {e}"))
}

/// Rolls the coordinator and waits for the rollout; returns how long it took. With `extra_env` the roll is the template change of one
/// `set env` (a name ending in `-` unsets it, its value ignored); with none it is `kubectl rollout restart`.
pub fn rollout_restart_coordinator(extra_env: &[(&str, &str)]) -> Result<Duration> {
    let started = std::time::Instant::now();
    if !extra_env.is_empty() {
        let mut args = vec!["set".to_string(), "env".to_string(), "deployment/coordinator".to_string()];
        for (name, value) in extra_env {
            args.push(if name.ends_with('-') { (*name).to_string() } else { format!("{name}={value}") });
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        k(&refs)?;
    } else {
        k(&["rollout", "restart", "deployment/coordinator"])?;
    }
    k(&["rollout", "status", "deployment/coordinator", "--timeout=900s"])?;
    let want = get_json("deployment/coordinator")?
        .pointer("/spec/replicas")
        .and_then(|v| v.as_u64())
        .unwrap_or(1) as usize;
    wait_ready(want)?;
    Ok(started.elapsed())
}

/// The value of the `kubeclaw_coordinator_leader` gauge of one pod (`/metrics` on 9004, through a port-forward).
fn leader_gauge(pod: &str) -> Result<u8> {
    let pf = port_forward_to_pod(pod, 9004)?;
    let text = reqwest::blocking::Client::new()
        .get(format!("http://127.0.0.1:{}/metrics", pf.local_port))
        .timeout(Duration::from_secs(15))
        .send()
        .and_then(|r| r.text())
        .map_err(|e| anyhow!("scraping {pod}: {e}"))?;
    let line = text
        .lines()
        .find(|l| l.starts_with("kubeclaw_coordinator_leader "))
        .ok_or_else(|| anyhow!("{pod} exposes no kubeclaw_coordinator_leader sample"))?;
    match line.split_whitespace().nth(1) {
        Some("1") => Ok(1),
        Some("0") => Ok(0),
        other => bail!("{pod}: unexpected leader gauge value {other:?}"),
    }
}

/// The one Ready coordinator pod whose `kubeclaw_coordinator_leader` gauge is 1. Polls until `until` (a failover settles within a
/// few seconds) and then fails naming what it saw: zero leaders, several leaders, or a scrape that failed.
pub fn leader_pod(until: Duration) -> Result<String> {
    let deadline = std::time::Instant::now() + until;
    loop {
        let seen = (|| -> Result<Vec<String>> {
            let mut leaders = Vec::new();
            for pod in ready_pods()? {
                if leader_gauge(&pod)? == 1 {
                    leaders.push(pod);
                }
            }
            Ok(leaders)
        })();
        let problem = match seen {
            Ok(l) if l.len() == 1 => return Ok(l.into_iter().next().unwrap_or_default()),
            Ok(l) => format!("{} pods report leader=1: {l:?}", l.len()),
            Err(e) => format!("{e:#}"),
        };
        if std::time::Instant::now() >= deadline {
            bail!("no single leader within {until:?}: {problem}");
        }
        std::thread::sleep(Duration::from_secs(2));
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
