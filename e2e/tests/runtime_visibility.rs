//! e2e for runtime visibility (docs/specs/2026-11-29-v2-runtime-visibility.md): the coordinator's turn, LLM, loop, pool and outbox
//! families after one ordinary turn; the broker's opt-in listener on 9005 behind `broker-metrics-ingress`; and the database-aware
//! readiness probe (`/readyz` on 9001). Scrapes use the in-cluster labelled-pod approach of metrics_endpoint.rs (the e2e overlay
//! sets both bind variables once; the policies are applied here and removed by drop guards).
//!
//! Needs a NetworkPolicy-enforcing cluster (the e2e Cilium profile), like metrics_endpoint. Run with `--test-threads=1`.
//! Distinct channel instance, user, namespaces and pod names from metrics_endpoint.rs; the coordinator policy is shared by name with
//! it (same file, same guard), so the two files must not run at the same time against ONE cluster (the gate runs files serially).
mod support;

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde_json::json;
use support::*;

const CHANNEL: &str = "rv-http";
const USER: &str = "rv-user";
const NATIVE_USER: &str = "e2e-user";
const COORDINATOR_POLICY: &str = "coordinator-metrics-ingress";
const BROKER_POLICY: &str = "broker-metrics-ingress";
const LABEL: &str = "kubeclaw.io/metrics-scraper";
const IMAGE: &str = "curlimages/curl:8.10.1";

/// The always-on background loops. Duplicated from `LOOP_NAMES` in crates/coordinator/src/supervise.rs (this crate does not depend
/// on the coordinator; a source test in the coordinator pins that list to the registered loops, and the coordinator's own
/// integration test asserts each is running).
const ALWAYS_ON_LOOPS: &[&str] = &[
    "channel_outbox",
    "service_notice",
    "hook_notice",
    "output_rules_refresher",
    "background_heartbeat",
    "scheduler",
    "capability_prober",
    "inbound_pruner",
    "link_code_pruner",
    "approval_pruner",
    "service_reaper",
    "lifecycle_worker",
    "task_event_worker",
    "readiness_checker",
    "outbox_sampler",
    "retention",
];

fn delete_ns(name: &str) {
    let _ = kubectl_cmd()
        .args(["delete", "namespace", name, "--ignore-not-found", "--wait=false"])
        .output();
}

struct NamespaceGuard(String);
impl Drop for NamespaceGuard {
    fn drop(&mut self) {
        delete_ns(&self.0);
    }
}

struct PolicyGuard(&'static str);
impl PolicyGuard {
    fn remove(name: &str) {
        let _ = kubectl_cmd()
            .args(["-n", NAMESPACE, "delete", "networkpolicy", name, "--ignore-not-found", "--wait=true", "--timeout=30s"])
            .output();
    }
}
impl Drop for PolicyGuard {
    fn drop(&mut self) {
        PolicyGuard::remove(self.0);
    }
}

struct RowsGuard;
impl RowsGuard {
    fn sweep() {
        for sql in [
            format!("DELETE FROM task WHERE conversation_id IN (SELECT id FROM conversation WHERE channel_instance_id = '{CHANNEL}')"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM quota_bucket WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("runtime_visibility cleanup failed ({sql}): {e:#}");
            }
        }
    }
}
impl Drop for RowsGuard {
    fn drop(&mut self) {
        RowsGuard::sweep();
    }
}

fn create_namespace(name: &str, labelled: bool) -> Result<NamespaceGuard> {
    let guard = NamespaceGuard(name.to_string());
    let mut labels = serde_json::Map::new();
    if labelled {
        labels.insert(LABEL.into(), json!("true"));
    }
    kubectl_apply(&json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": name, "labels": labels}}).to_string())?;
    Ok(guard)
}

/// Runs a curl pod in `ns` with the given extra labels and returns its log: `HTTP=<code>` (000 when the connection failed),
/// `CURL_EXIT=<rc>`, then the body. The pod always exits 0; the verdict is read from the log.
fn curl_pod(ns: &str, name: &str, labels: &[(&str, &str)], url: &str) -> Result<String> {
    let mut l = serde_json::Map::new();
    l.insert("app".into(), json!("rv-probe"));
    for (k, v) in labels {
        l.insert((*k).into(), json!(*v));
    }
    let script = format!(
        "code=$(curl -s --max-time 5 -o /tmp/body -w '%{{http_code}}' {url}); rc=$?; echo \"HTTP=$code\"; echo \"CURL_EXIT=$rc\"; \
         cat /tmp/body 2>/dev/null; exit 0"
    );
    let pod = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {"name": name, "namespace": ns, "labels": l},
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
            let p = kubectl(&["-n", ns, "get", "pod", name, "-o", "jsonpath={.status.phase}"])?;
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
    eprintln!("{name}: {}", logs.lines().take(2).collect::<Vec<_>>().join(" | "));
    Ok(logs)
}

fn scraper(ns: &str, name: &str, labelled: bool, ip: &str, port: u16) -> Result<String> {
    let labels: &[(&str, &str)] = if labelled { &[(LABEL, "true")] } else { &[] };
    curl_pod(ns, name, labels, &format!("http://{ip}:{port}/metrics"))
}

/// Polls a fresh labelled scraper until it gets 200 (the CNI needs a moment to program a new policy), up to 60 s.
fn scrape_until_ok(ns: &str, prefix: &str, ip: &str, port: u16) -> Result<String> {
    let started = std::time::Instant::now();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let logs = scraper(ns, &format!("{prefix}-{attempt}"), true, ip, port)?;
        if logs.contains("HTTP=200") {
            return Ok(logs);
        }
        if started.elapsed() >= Duration::from_secs(60) {
            bail!("labelled scraper never got 200 from {ip}:{port} within 60 s ({attempt} attempts); last: {logs}");
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

fn assert_denied(logs: &str, what: &str, leak: &str) {
    assert!(logs.contains("HTTP=000"), "{what}: expected the connection to fail: {logs}");
    // 28 = timeout (dropped by policy); 7 would mean refused, i.e. the port is closed rather than policy-denied.
    assert!(logs.contains("CURL_EXIT=28"), "{what}: expected curl exit 28 (dropped), not 7 (refused): {logs}");
    assert!(!logs.contains(leak), "{what}: leaked a body: {logs}");
}

fn pod_ip(app: &str) -> Result<String> {
    let ip = kubectl(&["-n", NAMESPACE, "get", "pod", "-l", &format!("app={app}"), "-o", "jsonpath={.items[0].status.podIP}"])?;
    let ip = ip.trim().to_string();
    if ip.is_empty() {
        return Err(anyhow!("{app} pod has no IP"));
    }
    Ok(ip)
}

/// The value of the first sample of `series` (a name with its exact label set, or a bare family name), if present.
fn sample(body: &str, series: &str) -> Option<f64> {
    body.lines()
        .find_map(|l| l.strip_prefix(series).and_then(|r| r.strip_prefix(' ')))
        .and_then(|v| v.trim().parse().ok())
}

fn policy_file(name: &str) -> Result<String> {
    // One file holds both policies; apply only the wanted document.
    let all = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/components/metrics/networkpolicy.yaml"))?;
    all.split("\n---\n")
        .find(|d| d.contains(&format!("\n  name: {name}\n")) || d.starts_with(&format!("name: {name}\n")))
        .map(|d| d.to_string())
        .ok_or_else(|| anyhow!("{name} not found in deploy/components/metrics/networkpolicy.yaml"))
}

#[test]
fn coordinator_metrics_show_turn_llm_loop_pool_and_outbox_families() -> Result<()> {
    ensure_control_plane()?;
    RowsGuard::sweep();
    PolicyGuard::remove(COORDINATOR_POLICY);
    let _rows = RowsGuard;
    let _policy = PolicyGuard(COORDINATOR_POLICY);

    // One ordinary turn: a plain message through the reference http adapter, answered by the fake LLM.
    let credential = seed_e2e_fixture(CHANNEL, USER, &[], &[])?;
    let credential_file = write_temp_credential("rv", &credential);
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(&channel_http_binary()?, &format!("http://127.0.0.1:{}", pf.local_port), CHANNEL, &credential_file)?;
    let reply = adapter.say(NATIVE_USER, &unique("rv-conv"), "hello runtime visibility", &unique("rv-key"))?;
    assert!(!reply.trim().is_empty(), "the turn produced a reply");

    // Per-process counters: probe the replica that ran (and counted) the turn; on one replica that is the pod.
    let ip = coordinator_ip_counting("kubeclaw_turns_total{kind=\"inbound\",outcome=\"completed\"}", 1.0)?;
    let ns = format!("{}-scrape", unique("rv").replace('_', "-"));
    let _g = create_namespace(&ns, true)?;
    kubectl_apply_in(NAMESPACE, &policy_file(COORDINATOR_POLICY)?)?;
    let body = scrape_until_ok(&ns, "rv-coord", &ip, 9004)?;

    let at_least = |series: &str, min: f64| {
        let v = sample(&body, series).unwrap_or_else(|| panic!("no `{series}` sample: {body}"));
        assert!(v >= min, "`{series}` is {v}, expected >= {min}: {body}");
    };
    at_least("kubeclaw_turns_total{kind=\"inbound\",outcome=\"completed\"}", 1.0);
    at_least("kubeclaw_llm_requests_total{outcome=\"ok\",provider=\"anthropic\"}", 1.0);
    at_least("kubeclaw_turn_seconds_count", 1.0);
    for name in ALWAYS_ON_LOOPS {
        let series = format!("kubeclaw_loop_running{{loop=\"{name}\"}}");
        assert_eq!(sample(&body, &series), Some(1.0), "`{series}` must be 1: {body}");
    }
    for name in ["scheduler", "outbox_sampler"] {
        at_least(&format!("kubeclaw_loop_last_success_timestamp_seconds{{loop=\"{name}\"}}"), 1.0);
    }
    assert!(sample(&body, "kubeclaw_db_pool_max_connections").is_some(), "pool gauge present: {body}");
    assert!(sample(&body, "kubeclaw_outbox_backlog{outbox=\"lifecycle\"}").is_some(), "lifecycle backlog present: {body}");
    Ok(())
}

#[test]
fn broker_metrics_are_reachable_only_by_labelled_scrapers() -> Result<()> {
    ensure_control_plane()?;
    PolicyGuard::remove(BROKER_POLICY);
    let _policy = PolicyGuard(BROKER_POLICY);

    let ip = pod_ip("broker")?;
    let id = unique("rvb").replace('_', "-");
    let scrape_ns = format!("{id}-scrape");
    let other_ns = format!("{id}-other");
    let _g1 = create_namespace(&scrape_ns, true)?;
    let _g2 = create_namespace(&other_ns, false)?;

    // Default-deny first: without the policy even a fully labelled pod is refused (the broker's base ingress admits no 9005).
    let before = scraper(&scrape_ns, "bscraper-before-policy", true, &ip, 9005)?;
    assert_denied(&before, "labelled pod before the policy (default-deny)", "kubeclaw_broker_");

    kubectl_apply_in(NAMESPACE, &policy_file(BROKER_POLICY)?)?;
    let a = scrape_until_ok(&scrape_ns, "bscraper", &ip, 9005)?;
    assert!(a.contains("# TYPE kubeclaw_broker_requests_total counter"), "(a) body carries the broker families: {a}");
    let b = scraper(&scrape_ns, "bunlabelled-pod", false, &ip, 9005)?;
    assert_denied(&b, "(b) unlabelled pod in the labelled namespace", "kubeclaw_broker_");
    let c = scraper(&other_ns, "blabelled-pod-wrong-ns", true, &ip, 9005)?;
    assert_denied(&c, "(c) labelled pod in an unlabelled namespace", "kubeclaw_broker_");
    Ok(())
}

#[test]
fn coordinator_readyz_answers_ok() -> Result<()> {
    ensure_control_plane()?;

    // The Deployment's readiness probe is the database-aware /readyz on 9001 (liveness and startup stay on /healthz).
    let path = kubectl(&[
        "-n", NAMESPACE, "get", "deployment", "coordinator", "-o",
        "jsonpath={.spec.template.spec.containers[?(@.name==\"coordinator\")].readinessProbe.httpGet.path}",
    ])?;
    assert_eq!(path.trim(), "/readyz", "readinessProbe path");
    let live = kubectl(&[
        "-n", NAMESPACE, "get", "deployment", "coordinator", "-o",
        "jsonpath={.spec.template.spec.containers[?(@.name==\"coordinator\")].livenessProbe.httpGet.path}",
    ])?;
    assert_eq!(live.trim(), "/healthz", "livenessProbe path");

    // The running pod is Ready through that probe.
    let ready = kubectl(&[
        "-n", NAMESPACE, "get", "pod", "-l", "app=coordinator", "-o",
        "jsonpath={.items[0].status.conditions[?(@.type==\"Ready\")].status}",
    ])?;
    assert_eq!(ready.trim(), "True", "the coordinator pod is Ready");

    // A direct in-cluster GET from a pod the base policy lets reach the blob listener (`kubeclaw.io/coordinator-client`, see
    // admin_port_policy.rs). Through the Service, which only routes to a Ready pod.
    let ns = NAMESPACE;
    let name = unique("rv-readyz").replace('_', "-");
    let logs = curl_pod(ns, &name, &[("kubeclaw.io/coordinator-client", "true")], "http://coordinator:9001/readyz");
    let _ = kubectl_cmd().args(["-n", ns, "delete", "pod", &name, "--ignore-not-found", "--wait=false"]).output();
    let logs = logs?;
    assert!(logs.contains("HTTP=200"), "/readyz answers 200: {logs}");
    assert!(logs.lines().any(|l| l.trim() == "ok"), "/readyz body is `ok`: {logs}");
    Ok(())
}
