//! e2e for the opt-in metrics listener (docs/specs/2026-11-23-v2-metrics-endpoint.md, §5): the coordinator serves `GET /metrics` on
//! 9004 (the e2e overlay sets `KUBECLAW_METRICS_BIND`), the base default-deny keeps the port closed, and `coordinator-metrics-ingress`
//! (deploy/components/metrics/networkpolicy.yaml, applied here) admits ONLY a pod labelled `kubeclaw.io/metrics-scraper=true` in a
//! namespace carrying the same label. The pod IP is probed directly (no port-forward, no kubelet check) from `curlimages/curl` pods.
//!
//! Needs a NetworkPolicy-enforcing cluster (the e2e Cilium profile), like netpol_probe. Run with `--test-threads=1`.
mod support;

use std::time::Duration;

use anyhow::{bail, Result};
use serde_json::json;
use support::*;

const CHANNEL: &str = "mx-http";
const USER: &str = "mx-user";
const NATIVE_USER: &str = "e2e-user";
const POLICY: &str = "coordinator-metrics-ingress";
const LABEL: &str = "kubeclaw.io/metrics-scraper";
const IMAGE: &str = "curlimages/curl:8.10.1";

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

struct PolicyGuard;
impl PolicyGuard {
    fn remove() {
        let _ = kubectl_cmd()
            .args(["-n", NAMESPACE, "delete", "networkpolicy", POLICY, "--ignore-not-found", "--wait=true", "--timeout=30s"])
            .output();
    }
}
impl Drop for PolicyGuard {
    fn drop(&mut self) {
        PolicyGuard::remove();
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
                eprintln!("metrics_endpoint cleanup failed ({sql}): {e:#}");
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

/// Runs a curl pod in `ns` and returns its log: `HTTP=<code>` (000 when the connection failed), `CURL_EXIT=<rc>`, then the body.
/// The pod always exits 0; the verdict is read from the log.
fn probe(ns: &str, name: &str, labelled: bool, ip: &str) -> Result<String> {
    let mut labels = serde_json::Map::new();
    labels.insert("app".into(), json!("metrics-probe"));
    if labelled {
        labels.insert(LABEL.into(), json!("true"));
    }
    let script = format!(
        "code=$(curl -s --max-time 5 -o /tmp/body -w '%{{http_code}}' http://{ip}:9004/metrics); rc=$?; echo \"HTTP=$code\"; echo \"CURL_EXIT=$rc\"; \
         [ \"$code\" = 200 ] && echo \"PASS $NAME\" || echo \"FAIL $NAME\"; cat /tmp/body 2>/dev/null; exit 0"
    );
    let pod = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {"name": name, "namespace": ns, "labels": labels},
        "spec": {
            "restartPolicy": "Never", "automountServiceAccountToken": false, "activeDeadlineSeconds": 120,
            "securityContext": {"runAsNonRoot": true, "runAsUser": 100, "seccompProfile": {"type": "RuntimeDefault"}},
            "containers": [{
                "name": "probe", "image": IMAGE, "imagePullPolicy": "IfNotPresent",
                "env": [{"name": "NAME", "value": name}],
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
    eprintln!("{name}: {}", logs.lines().take(3).collect::<Vec<_>>().join(" | "));
    Ok(logs)
}

fn assert_denied(logs: &str, what: &str) {
    assert!(logs.contains("HTTP=000"), "{what}: expected the connection to fail: {logs}");
    // 28 = timeout (the packets were dropped); 7 would mean refused, i.e. the port is closed rather than policy-denied.
    assert!(logs.contains("CURL_EXIT=28"), "{what}: expected curl exit 28 (dropped), not 7 (refused): {logs}");
    assert!(logs.contains("FAIL "), "{what}: {logs}");
    assert!(!logs.contains("kubeclaw_agent_runs_total"), "{what}: leaked a body: {logs}");
}

#[test]
fn metrics_endpoint_is_reachable_only_by_labelled_scrapers() -> Result<()> {
    ensure_control_plane()?;
    RowsGuard::sweep();
    PolicyGuard::remove();
    let _rows = RowsGuard;
    let _policy = PolicyGuard;

    // Record one agent run (a foreground subagent), exactly as subagents.rs does.
    let grants = ["tool:kubeclaw/run_agent", "tool:kubeclaw/start_agent", "tool:kubeclaw/join_tasks", "tool:http_get", "agent:general"];
    let extra = ["--register-tool", "http_get:tool-http-get:e2e:echo-passthrough", "--grant-tool", "http_get"];
    let credential = seed_e2e_fixture_with_capability_and(CHANNEL, USER, &grants, &[], &extra)?;
    let credential_file = write_temp_credential("mx", &credential);
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(&channel_http_binary()?, &format!("http://127.0.0.1:{}", pf.local_port), CHANNEL, &credential_file)?;
    let conv = unique("mx-conv");
    let call = json!([{"name": "kubeclaw/run_agent", "input": {"profile": "general", "task": "CALL_TOOL:http_get:{\"path\":\"/get?m=metrics-4711\"}"}}]);
    adapter.say(NATIVE_USER, &conv, &format!("CALL_TOOLS:{call}"), &unique("mx-key"))?;
    let done = psql_scalar(&format!(
        "SELECT count(*) FROM agent_run WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' AND status = 'completed'"
    ))?;
    assert_eq!(done, "1", "one completed run recorded");

    // The counter is per process: on the HA profile the run was counted by whichever of the three replicas ran the turn. Probe the
    // IP of a pod that counted it (read through a port-forward to each pod, which the NetworkPolicy does not see); one replica is
    // simply that pod.
    let ip = coordinator_ip_counting("kubeclaw_agent_runs_total{profile=\"general\",mode=\"foreground\",status=\"completed\",started_by=\"model\"}", 1.0)?;

    let id = unique("mx").replace('_', "-");
    let scrape_ns = format!("{id}-scrape");
    let other_ns = format!("{id}-other");
    let _g1 = create_namespace(&scrape_ns, true)?;
    let _g2 = create_namespace(&other_ns, false)?;

    // Default-deny first: with no metrics policy even the fully labelled pod is refused (the base ingress admits no 9004).
    let before = probe(&scrape_ns, "scraper-before-policy", true, &ip)?;
    assert_denied(&before, "labelled pod before the policy (default-deny)");

    let np = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/components/metrics/networkpolicy.yaml"))?;
    kubectl_apply_in(NAMESPACE, &np)?;

    // (a) labelled pod, labelled namespace: 200 with the families. Poll the positive probe (a fresh pod per attempt) until the CNI has
    // programmed the new policy, up to about 60 s; only then run the negatives.
    let started = std::time::Instant::now();
    let mut attempt = 0;
    let a = loop {
        attempt += 1;
        let name = format!("scraper-{attempt}");
        let logs = probe(&scrape_ns, &name, true, &ip)?;
        if logs.contains("HTTP=200") {
            break logs;
        }
        if started.elapsed() >= Duration::from_secs(60) {
            bail!("(a) labelled scraper never got 200 within 60 s ({attempt} attempts); last: {logs}");
        }
        std::thread::sleep(Duration::from_secs(3));
    };
    assert!(a.contains("HTTP=200"), "(a) labelled scraper must get 200: {a}");
    assert!(a.contains("PASS scraper-"), "(a) {a}");
    assert!(a.contains("kubeclaw_agent_runs_total"), "(a) body carries the runs counter: {a}");
    // A SAMPLE line (not just HELP/TYPE) proves the recorded run was counted.
    let sample_prefix = "kubeclaw_agent_runs_total{profile=\"general\",mode=\"foreground\",status=\"completed\",started_by=\"model\"} ";
    let value: f64 = a
        .lines()
        .find_map(|l| l.strip_prefix(sample_prefix))
        .unwrap_or_else(|| panic!("(a) no `{sample_prefix}` sample line: {a}"))
        .trim()
        .parse()
        .expect("sample value parses");
    assert!(value >= 1.0, "(a) the recorded run is counted (value {value}): {a}");
    // (b) unlabelled pod in the labelled namespace.
    let b = probe(&scrape_ns, "unlabelled-pod", false, &ip)?;
    assert_denied(&b, "(b) unlabelled pod in the labelled namespace");
    // (c) labelled pod in an unlabelled namespace.
    let c = probe(&other_ns, "labelled-pod-wrong-ns", true, &ip)?;
    assert_denied(&c, "(c) labelled pod in an unlabelled namespace");
    Ok(())
}
