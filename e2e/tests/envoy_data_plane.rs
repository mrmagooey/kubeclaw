//! The Envoy data plane as deployed (docs/specs/2026-12-19-v2-envoy-egress.md 5.8 to 5.12, N4): the pod's port plan, readiness of
//! both containers, one pod replacement per rollout and rollback with the coordinator untouched, no residue after a rollback, Envoy's
//! 503 while the broker container is dead, and the `unsupported_position` report for a body-position entry.
//!
//! Every cluster test needs the Envoy profile (`KUBECLAW_E2E_DATA_PLANE=envoy`, overlay `e2e/manifests-envoy`). The Rust-profile full
//! gate runs every cluster file, so on any other profile each test prints `SKIPPED:` and passes (token_binding.rs has the same plane-gated skips).
mod support;
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};
use support::{
    admin_session, create_binary_secret, ensure_control_plane, kubectl, kubectl_apply, kubectl_cmd,
    mint, shared_ring, wait_for_rollout_stable, wait_until, PortForward, NAMESPACE,
};

const REAL_SECRET: &str = "upstream-secret-abc123"; // broker-credentials/demo-secret-token
const BROKER: &str = "http://broker.kubeclaw-e2e.svc.cluster.local:8443";
const REFUSAL: &str = "credential position not supported by this data plane";

/// The one place the skip is decided: `Some(notice)` when this profile is not the Envoy one.
fn skip_notice(data_plane: Option<&str>) -> Option<&'static str> {
    (!support::data_plane_is_envoy_value(data_plane))
        .then_some("SKIPPED: KUBECLAW_E2E_DATA_PLANE is not envoy")
}

/// True (after printing the notice) when the test must not run on this profile.
fn skipped() -> bool {
    match skip_notice(std::env::var("KUBECLAW_E2E_DATA_PLANE").ok().as_deref()) {
        Some(notice) => {
            println!("{notice}");
            true
        }
        None => false,
    }
}

#[test]
fn the_skip_runs_unless_the_data_plane_is_exactly_envoy() {
    assert!(skip_notice(None).is_some_and(|n| n.starts_with("SKIPPED:")));
    for other in ["", "rust", "Envoy", " envoy", "envoy "] {
        assert!(skip_notice(Some(other)).is_some(), "{other:?}");
    }
    assert!(skip_notice(Some("envoy")).is_none());
}

// ---------- overlay and pod helpers ----------

fn overlay(data_plane: &str) -> Result<&'static str> {
    support::overlay_dir_for(Some("1"), Some(data_plane))
}

fn apply_overlay(dir: &str) -> Result<()> {
    support::apply_rendered(&support::render_overlay(&support::layer_of(dir)?)?)
}

fn settle_broker() -> Result<()> {
    wait_for_rollout_stable(
        "broker",
        "app=broker",
        Duration::from_secs(240),
        Duration::from_secs(90),
    )
}

fn restore_envoy() -> Result<()> {
    apply_overlay(overlay("envoy")?)?;
    settle_broker()
}

/// What the cluster looks like, for a failed restore's message.
fn broker_state() -> String {
    kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "deployment,pods",
        "-l",
        "app=broker",
        "-o",
        "wide",
    ])
    .unwrap_or_else(|e| format!("<unreadable: {e:#}>"))
}

/// Restores the Envoy overlay (and waits for the broker). A test calls `finish()` at its end so a failed restore FAILS the test with the
/// cluster state in the message; Drop is the best-effort path for an early return or panic and prints the state loudly.
#[derive(Default)]
struct RestoreEnvoy {
    done: bool,
}
impl RestoreEnvoy {
    fn finish(mut self) -> Result<()> {
        self.done = true;
        restore_envoy().with_context(|| format!("RESTORING THE ENVOY OVERLAY FAILED; the profile is NOT in the envoy state. Cluster now:\n{}", broker_state()))
    }
}
impl Drop for RestoreEnvoy {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if let Err(e) = restore_envoy() {
            eprintln!("envoy_data_plane: RESTORING THE ENVOY OVERLAY FAILED ({e:#}); the profile is NOT in the envoy state. Cluster now:\n{}", broker_state());
        }
    }
}

fn pods_json(selector: &str) -> Result<Vec<Value>> {
    let raw = kubectl(&["-n", NAMESPACE, "get", "pods", "-l", selector, "-o", "json"])?;
    let v: Value = serde_json::from_str(&raw)?;
    Ok(v["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p["metadata"]["deletionTimestamp"].is_null())
        .collect())
}

fn the_pod(selector: &str) -> Result<Value> {
    let mut pods = pods_json(selector)?;
    ensure!(
        pods.len() == 1,
        "expected exactly one {selector} pod, got {}",
        pods.len()
    );
    Ok(pods.remove(0))
}

fn uid(pod: &Value) -> String {
    pod["metadata"]["uid"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn name(pod: &Value) -> String {
    pod["metadata"]["name"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn names(list: &Value) -> Vec<String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["name"].as_str())
        .map(String::from)
        .collect()
}

fn pod_ready(pod: &Value) -> bool {
    pod["status"]["conditions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|c| c["type"] == "Ready" && c["status"] == "True")
}

fn container_status<'a>(pod: &'a Value, container: &str) -> &'a Value {
    pod["status"]["containerStatuses"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["name"] == container)
        .unwrap_or(&Value::Null)
}

/// `(container, port name or "", containerPort)` for every declared port of the pod's regular containers.
fn declared_ports(spec: &Value) -> Vec<(String, String, i64)> {
    let mut out = Vec::new();
    for c in spec["containers"].as_array().into_iter().flatten() {
        for p in c["ports"].as_array().into_iter().flatten() {
            out.push((
                c["name"].as_str().unwrap_or_default().to_string(),
                p["name"].as_str().unwrap_or_default().to_string(),
                p["containerPort"].as_i64().unwrap_or(0),
            ));
        }
    }
    out
}

fn http_status(url: &str, timeout: Duration) -> Result<(u16, String)> {
    let resp = reqwest::blocking::Client::new()
        .get(url)
        .timeout(timeout)
        .send()
        .with_context(|| format!("GET {url}"))?;
    let status = resp.status().as_u16();
    Ok((status, resp.text().unwrap_or_default()))
}

fn pod_forward(pod: &Value, port: u16) -> Result<PortForward> {
    PortForward::start_target(NAMESPACE, &format!("pod/{}", name(pod)), port)
}

// ---------- workload probe Jobs (cred_positions.rs's Job, shared through support) ----------

/// Mints a token for `entries`, runs `script` in a workload probe Job and returns its log. Removes the Job and Secret afterwards.
fn run_probe(job: &str, entries: &[&str], script: &str) -> Result<String> {
    struct Cleanup(String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = kubectl(&[
                "-n",
                NAMESPACE,
                "delete",
                "job",
                &self.0,
                "--ignore-not-found",
                "--wait=true",
            ]);
            let _ = kubectl(&[
                "-n",
                NAMESPACE,
                "delete",
                "secret",
                &format!("{}-token", self.0),
                "--ignore-not-found",
            ]);
        }
    }
    ensure_control_plane()?;
    let token = mint(shared_ring(), job, "e2e-principal", entries, 120)?;
    let _cleanup = Cleanup(job.to_string());
    let secret = format!("{job}-token");
    let _ = kubectl(&[
        "-n",
        NAMESPACE,
        "delete",
        "job",
        job,
        "--ignore-not-found",
        "--wait=true",
    ]);
    create_binary_secret(&secret, "token", token.as_bytes())?;
    kubectl_apply(&support::workload_probe_job(job, &secret, script))?;
    if let Err(e) = kubectl(&[
        "-n",
        NAMESPACE,
        "wait",
        "--for=condition=complete",
        &format!("job/{job}"),
        "--timeout=120s",
    ]) {
        let logs = kubectl(&["-n", NAMESPACE, "logs", &format!("job/{job}")]).unwrap_or_default();
        bail!("probe Job {job} did not complete: {e:#}\n--- logs ---\n{logs}");
    }
    kubectl(&["-n", NAMESPACE, "logs", &format!("job/{job}")])
}

// ---------- tests ----------

#[test]
fn the_envoy_pod_has_the_port_plan_and_unique_port_names() -> Result<()> {
    if skipped() {
        return Ok(());
    }
    ensure_control_plane()?;
    let pod = the_pod("app=broker")?;
    let spec = &pod["spec"];
    ensure!(
        names(&spec["containers"]) == ["broker", "envoy"],
        "containers: {:?}",
        names(&spec["containers"])
    );
    ensure!(
        names(&spec["initContainers"]) == ["envoy-roots"],
        "initContainers: {:?}",
        names(&spec["initContainers"])
    );
    let init = &pod["status"]["initContainerStatuses"][0];
    ensure!(
        init["state"]["terminated"]["exitCode"] == 0,
        "envoy-roots must have terminated 0: {init}"
    );

    let ports = declared_ports(spec);
    let named: Vec<&str> = ports
        .iter()
        .map(|(_, n, _)| n.as_str())
        .filter(|n| !n.is_empty())
        .collect();
    let unique: BTreeSet<&&str> = named.iter().collect();
    ensure!(
        unique.len() == named.len(),
        "container port names must be unique across the pod: {ports:?}"
    );
    for want in [
        ("envoy", "http", 8443),
        ("envoy", "envoy-stats", 9006),
        ("envoy", "envoy-health", 9007),
    ] {
        ensure!(
            ports
                .iter()
                .any(|(c, n, p)| (c.as_str(), n.as_str(), *p) == want),
            "missing {want:?} in {ports:?}"
        );
    }
    for want in [
        ("broker", "internal", 8444),
        ("broker", "broker-health", 9008),
    ] {
        ensure!(
            ports
                .iter()
                .any(|(c, n, p)| (c.as_str(), n.as_str(), *p) == want),
            "missing {want:?} in {ports:?}"
        );
    }
    ensure!(
        !ports.iter().any(|(c, _, p)| c == "broker" && *p == 8443),
        "the broker must not declare 8443: {ports:?}"
    );

    // distroless: no exec into Envoy, so read its listeners through a port-forward to the pod.
    let health = pod_forward(&pod, 9007)?;
    for path in ["ready", "live"] {
        let (status, body) = http_status(
            &format!("http://127.0.0.1:{}/{path}", health.local_port),
            Duration::from_secs(10),
        )?;
        ensure!(status == 200, "/{path} on 9007: {status} {body}");
    }
    let stats = pod_forward(&pod, 9006)?;
    let (status, body) = http_status(
        &format!("http://127.0.0.1:{}/stats/prometheus", stats.local_port),
        Duration::from_secs(10),
    )?;
    ensure!(
        status == 200 && body.contains("envoy_cluster_"),
        "/stats/prometheus on 9006: {status}"
    );
    let (status, _) = http_status(
        &format!("http://127.0.0.1:{}/stats", stats.local_port),
        Duration::from_secs(10),
    )?;
    ensure!(
        status == 404,
        "/stats on 9006 must be 404 (only /stats/prometheus is served): {status}"
    );
    Ok(())
}

#[test]
fn pod_is_ready_only_when_both_containers_are_ready_and_traffic_flows() -> Result<()> {
    if skipped() {
        return Ok(());
    }
    ensure_control_plane()?;
    let pod = the_pod("app=broker")?;
    ensure!(
        pod_ready(&pod),
        "the broker pod is not Ready: {}",
        pod["status"]["conditions"]
    );
    for c in ["broker", "envoy"] {
        ensure!(
            container_status(&pod, c)["ready"] == true,
            "container {c} is not ready: {}",
            container_status(&pod, c)
        );
    }
    // M9: a header-position entry stamped through the Service (Envoy) reaches the echo upstream with the broker's secret.
    let script = format!(
        r#"T=$(cat /var/run/kubeclaw/token)
echo HEADER_BEGIN; curl -s -H "x-kubeclaw-token: $T" -H 'X-Subscription-Token: attacker' "{BROKER}/echo-pos-header/anything"; echo; echo HEADER_END"#
    );
    let logs = run_probe("envoy-dp-header", &["echo-pos-header"], &script)?;
    let a = logs.find("HEADER_BEGIN").context("HEADER_BEGIN missing")? + "HEADER_BEGIN".len();
    let b = logs.find("HEADER_END").context("HEADER_END missing")?;
    let h: Value = serde_json::from_str(logs[a..b].trim())
        .with_context(|| format!("the echo answer is not JSON: {logs}"))?;
    ensure!(
        h["headers"]["X-Subscription-Token"] == serde_json::json!([REAL_SECRET]),
        "raw secret as the header, once: {h}"
    );
    ensure!(
        !h.to_string().contains("attacker"),
        "no caller value reached the upstream: {h}"
    );
    Ok(())
}

/// The shape of a broker pod on the Rust plane (the rollback target): one container, no initContainer, `http` 8443, `internal`
/// and `metrics` ports, probes on 8443, and nothing the Envoy component adds.
fn assert_rust_pod(pod: &Value) -> Result<()> {
    let spec = &pod["spec"];
    ensure!(
        names(&spec["containers"]) == ["broker"],
        "containers after rollback: {:?}",
        names(&spec["containers"])
    );
    ensure!(
        spec["initContainers"]
            .as_array()
            .is_none_or(|a| a.is_empty()),
        "initContainers after rollback: {}",
        spec["initContainers"]
    );
    let ports = declared_ports(spec);
    for want in [("http", 8443), ("internal", 8444), ("metrics", 9005)] {
        ensure!(
            ports.iter().any(|(_, n, p)| (n.as_str(), *p) == want),
            "missing {want:?} in {ports:?}"
        );
    }
    ensure!(
        !ports.iter().any(|(_, _, p)| *p == 9008),
        "broker-health must be gone: {ports:?}"
    );
    let broker = &spec["containers"][0];
    for probe in ["readinessProbe", "livenessProbe"] {
        ensure!(
            broker[probe]["httpGet"]["port"] == "http" || broker[probe]["httpGet"]["port"] == 8443,
            "{probe}: {}",
            broker[probe]
        );
    }
    Ok(())
}

/// Residue check on the Deployment's template (what the pod would be created from).
fn assert_no_envoy_residue(template_spec: &Value) -> Result<()> {
    let env: Vec<String> = template_spec["containers"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|c| c["env"].as_array().cloned().unwrap_or_default())
        .filter_map(|e| e["name"].as_str().map(String::from))
        .collect();
    ensure!(
        !env.iter().any(|n| n == "KUBECLAW_BROKER_DATA_PLANE"),
        "KUBECLAW_BROKER_DATA_PLANE survived the rollback: {env:?}"
    );
    let volumes = names(&template_spec["volumes"]);
    ensure!(
        !volumes.iter().any(|v| v.starts_with("envoy-")),
        "envoy volumes survived the rollback: {volumes:?}"
    );
    Ok(())
}

fn broker_template_spec() -> Result<Value> {
    let raw = kubectl(&["-n", NAMESPACE, "get", "deployment", "broker", "-o", "json"])?;
    let d: Value = serde_json::from_str(&raw)?;
    Ok(d["spec"]["template"]["spec"].clone())
}

/// Applies `data_plane`'s overlay, waits for the broker rollout and returns the one resulting pod, asserting it is a NEW pod (its uid is
/// not in `before`) and that the coordinator pod `coordinator` is unchanged.
fn switch_plane(
    data_plane: &str,
    before: &[String],
    coordinator: &Value,
    revision: &mut i64,
) -> Result<Value> {
    apply_overlay(overlay(data_plane)?)?;
    settle_broker()?;
    let now = broker_revision()?;
    ensure!(now == *revision + 1, "the {data_plane} switch must be exactly one Deployment revision (one pod replacement): {} -> {now}", *revision);
    *revision = now;
    let pod = the_pod("app=broker")?;
    ensure!(
        !before.contains(&uid(&pod)),
        "applying the {data_plane} overlay left the old broker pod in place"
    );
    let coord = the_pod("app=coordinator")?;
    ensure!(
        uid(&coord) == uid(coordinator)
            && coord["status"]["startTime"] == coordinator["status"]["startTime"],
        "the coordinator pod changed during the {data_plane} switch: {} -> {}",
        uid(coordinator),
        uid(&coord)
    );
    Ok(pod)
}

/// `deployment.kubernetes.io/revision` of deployment/broker: it grows by one per ReplicaSet the Deployment rolls to.
fn broker_revision() -> Result<i64> {
    let raw = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "deployment",
        "broker",
        "-o",
        "jsonpath={.metadata.annotations.deployment\\.kubernetes\\.io/revision}",
    ])?;
    raw.trim()
        .parse()
        .with_context(|| format!("the broker revision annotation is not a number: {raw:?}"))
}

fn all_broker_uids() -> Result<Vec<String>> {
    // Pods of every generation seen so far are tracked by the caller; this reads the live ones.
    Ok(pods_json("app=broker")?.iter().map(uid).collect())
}

#[test]
fn rollout_rust_to_envoy_and_rollback_are_one_pod_replacement_each_with_the_coordinator_unchanged(
) -> Result<()> {
    if skipped() {
        return Ok(());
    }
    ensure_control_plane()?;
    let restore = RestoreEnvoy::default();
    let coordinator = the_pod("app=coordinator")?;
    let mut seen = all_broker_uids()?;
    let mut revision = broker_revision()?;

    let rust_pod = switch_plane("rust", &seen, &coordinator, &mut revision)?;
    assert_rust_pod(&rust_pod)?;
    seen.push(uid(&rust_pod));
    ensure!(
        pods_json("app=broker")?.len() == 1,
        "exactly one broker pod after the rollback"
    );

    let envoy_pod = switch_plane("envoy", &seen, &coordinator, &mut revision)?;
    ensure!(
        names(&envoy_pod["spec"]["containers"]) == ["broker", "envoy"],
        "containers after the rollout"
    );
    ensure!(
        pod_ready(&envoy_pod),
        "the Envoy pod is not Ready after the rollout"
    );
    ensure!(
        pods_json("app=broker")?.len() == 1,
        "exactly one broker pod after the rollout"
    );
    restore.finish()
}

#[test]
fn rollback_leaves_no_envoy_residue_in_the_pod_and_a_second_apply_changes_nothing() -> Result<()> {
    if skipped() {
        return Ok(());
    }
    ensure_control_plane()?;
    let restore = RestoreEnvoy::default();
    let coordinator = the_pod("app=coordinator")?;
    let seen = all_broker_uids()?;
    let mut revision = broker_revision()?;

    let rust_pod = switch_plane("rust", &seen, &coordinator, &mut revision)?;
    assert_rust_pod(&rust_pod)?;
    assert_no_envoy_residue(&broker_template_spec()?)?;
    apply_overlay(overlay("rust")?)?;
    settle_broker()?;
    ensure!(
        uid(&the_pod("app=broker")?) == uid(&rust_pod),
        "a second apply of the rust overlay replaced the broker pod"
    );
    ensure!(
        broker_revision()? == revision,
        "a second apply of the rust overlay rolled the Deployment"
    );

    let mut seen = seen;
    seen.push(uid(&rust_pod));
    let envoy_pod = switch_plane("envoy", &seen, &coordinator, &mut revision)?;
    apply_overlay(overlay("envoy")?)?;
    settle_broker()?;
    ensure!(
        uid(&the_pod("app=broker")?) == uid(&envoy_pod),
        "a second apply of the envoy overlay replaced the broker pod"
    );
    ensure!(
        broker_revision()? == revision,
        "a second apply of the envoy overlay rolled the Deployment"
    );
    restore.finish()
}

// ---------- killing the broker container ----------

/// The node-side docker container id of `container` in `pod`; refuses a profile whose runtime is not docker.
fn docker_container_id(pod: &str, container: &str) -> Result<String> {
    let runtime = kubectl(&[
        "get",
        "nodes",
        "-o",
        "jsonpath={.items[0].status.nodeInfo.containerRuntimeVersion}",
    ])?;
    ensure!(
        runtime.trim().starts_with("docker://"),
        "STOP: the profile's runtime is {runtime:?}, not docker: the kill step needs docker"
    );
    let filter = format!(
        "docker ps -q --filter label=io.kubernetes.pod.namespace={NAMESPACE} --filter label=io.kubernetes.pod.name={pod} --filter label=io.kubernetes.container.name={container}"
    );
    let out = std::process::Command::new("timeout")
        .args([
            "60",
            "minikube",
            "-p",
            &support::kube_context(),
            "ssh",
            "--",
            &filter,
        ])
        .output()
        .context("minikube ssh")?;
    ensure!(
        out.status.success(),
        "minikube ssh docker ps failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    ensure!(
        !id.is_empty() && !id.contains('\n'),
        "expected one running {container} container in {pod}, got {id:?}"
    );
    Ok(id)
}

fn docker_kill(id: &str) -> Result<()> {
    let out = std::process::Command::new("timeout")
        .args([
            "60",
            "minikube",
            "-p",
            &support::kube_context(),
            "ssh",
            "--",
            &format!("docker kill {id}"),
        ])
        .output()
        .context("minikube ssh")?;
    ensure!(
        out.status.success(),
        "docker kill {id} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

/// What the outage looked like. The pod's Ready=false is proven by the `kubectl wait` watch (a polled look can miss a short window).
/// Envoy's 503 answers live only while the broker is down (about 1 to 4 s: the restart plus the 1 s authz health interval at each
/// edge), so they are watched by two independent tight pollers (short per-call timeouts, own threads), never by serial slow calls.
#[derive(Default)]
struct Outage {
    pod_unready: bool,
    broker_container_unready: bool,
}

/// One background poller: it records the first time `probe` reported "seen" (ms since `t0`), and stops when told to.
struct Poller {
    first_seen_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

const NOT_SEEN: u64 = u64::MAX;

impl Poller {
    fn start(t0: Instant, every: Duration, probe: impl Fn() -> bool + Send + 'static) -> Poller {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        let first_seen_ms = std::sync::Arc::new(AtomicU64::new(NOT_SEEN));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let (seen, halt) = (first_seen_ms.clone(), stop.clone());
        let handle = std::thread::spawn(move || {
            while !halt.load(Ordering::Relaxed) {
                if probe() {
                    let ms = t0.elapsed().as_millis() as u64;
                    let _ =
                        seen.compare_exchange(NOT_SEEN, ms, Ordering::Relaxed, Ordering::Relaxed);
                }
                std::thread::sleep(every);
            }
        });
        Poller {
            first_seen_ms,
            stop,
            handle: Some(handle),
        }
    }

    fn first_seen(&self) -> Option<u64> {
        let v = self
            .first_seen_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        (v != NOT_SEEN).then_some(v)
    }
}

impl Drop for Poller {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn status_of(req: reqwest::blocking::RequestBuilder) -> Option<u16> {
    req.send().ok().map(|r| r.status().as_u16())
}

/// Starts the two pollers BEFORE the kill. A refused or timed-out request is "not yet", never a pass.
fn start_outage_pollers(
    t0: Instant,
    token: String,
    http_port: u16,
    health_port: u16,
) -> (Poller, Poller) {
    let ready = Poller::start(t0, Duration::from_millis(50), move || {
        let c = reqwest::blocking::Client::new();
        let req = c
            .get(format!("http://127.0.0.1:{health_port}/ready"))
            .timeout(Duration::from_millis(1000));
        status_of(req) == Some(503)
    });
    let catalog = Poller::start(t0, Duration::from_millis(100), move || {
        let c = reqwest::blocking::Client::new();
        let req = c
            .get(format!(
                "http://127.0.0.1:{http_port}/echo-pos-header/anything"
            ))
            .header("x-kubeclaw-token", &token)
            .timeout(Duration::from_millis(2000));
        status_of(req) == Some(503)
    });
    (ready, catalog)
}

fn observe_pod(seen: &mut Outage, pod_name: &str) -> Result<()> {
    let pod = the_pod("app=broker")?;
    ensure!(
        name(&pod) == pod_name,
        "the broker pod was replaced during the outage"
    );
    if !pod_ready(&pod) {
        seen.pod_unready = true;
        seen.broker_container_unready |= container_status(&pod, "broker")["ready"] == false;
    }
    Ok(())
}

#[test]
fn killing_the_broker_container_makes_the_pod_unready_and_envoy_answers_503() -> Result<()> {
    if skipped() {
        return Ok(());
    }
    ensure_control_plane()?;
    let restore = RestoreEnvoy::default();
    let pod = the_pod("app=broker")?;
    ensure!(
        pod_ready(&pod),
        "the broker pod must be Ready before the kill"
    );
    let pod_name = name(&pod);
    let envoy_restarts = container_status(&pod, "envoy")["restartCount"]
        .as_i64()
        .unwrap_or(0);
    let broker_restarts = container_status(&pod, "broker")["restartCount"]
        .as_i64()
        .unwrap_or(0);

    // Port-forwards to the POD (not the Service): the Service drops an unready pod's endpoint, and the point is what Envoy answers.
    let http = pod_forward(&pod, 8443)?;
    let health = pod_forward(&pod, 9007)?;
    let (status, body) = http_status(
        &format!("http://127.0.0.1:{}/healthz", http.local_port),
        Duration::from_secs(5),
    )?;
    ensure!(
        status == 200,
        "/healthz through Envoy before the kill: {status} {body}"
    );
    let token = mint(
        shared_ring(),
        "envoy-dp-kill",
        "e2e-principal",
        &["echo-pos-header"],
        300,
    )?;

    let id = docker_container_id(&pod_name, "broker")?;
    // A watch started BEFORE the kill: it sees Ready go true -> false however short the window is.
    let unready_watch = kubectl_cmd()
        .args([
            "-n",
            NAMESPACE,
            "wait",
            "--for=condition=Ready=false",
            &format!("pod/{pod_name}"),
            "--timeout=60s",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("spawning kubectl wait")?;
    let pollers = start_outage_pollers(
        Instant::now(),
        token.clone(),
        http.local_port,
        health.local_port,
    );
    docker_kill(&id)?;
    let seen = std::cell::RefCell::new(Outage::default());
    let (ready_poll, catalog_poll) = pollers;
    // A first kill of a fresh pod restarts the broker at once (no CrashLoopBackOff yet): gRPC is back in well under Envoy's 1 s health
    // interval, so /ready may never see authz unhealthy. The property under test is "Envoy answers 503 while the broker is down", so
    // keep the broker down: kill each restarted container (at most 3 kills) until /ready has answered 503; the kubelet's restart
    // backoff (10 s, then 20 s) then holds the outage open.
    let mut kills = (1u32, Instant::now());
    let outcome = wait_until(
        "the pod unready with Envoy answering 503",
        Duration::from_secs(30),
        Duration::from_millis(300),
        || {
            observe_pod(&mut seen.borrow_mut(), &pod_name)?;
            if ready_poll.first_seen().is_none()
                && kills.0 < 3
                && kills.1.elapsed() >= Duration::from_secs(3)
            {
                // No running broker container is "restarting", not an error.
                if let Ok(id) = docker_container_id(&pod_name, "broker") {
                    docker_kill(&id)?;
                    kills = (kills.0 + 1, Instant::now());
                }
            }
            Ok(
                (ready_poll.first_seen().is_some() && catalog_poll.first_seen().is_some())
                    .then_some(()),
            )
        },
        || {
            let s = seen.borrow();
            format!(
                "pod_unready={} broker_container_unready={} catalog_503_at_ms={:?} envoy_ready_503_at_ms={:?}",
                s.pod_unready,
                s.broker_container_unready,
                catalog_poll.first_seen(),
                ready_poll.first_seen()
            )
        },
    );
    outcome?;
    drop((ready_poll, catalog_poll));
    let watched = unready_watch.wait_with_output().context("kubectl wait")?;
    ensure!(
        watched.status.success(),
        "the pod never reported Ready=false after the broker container was killed: {}",
        String::from_utf8_lossy(&watched.stderr)
    );

    // Recovery: the container restarts, the pod becomes Ready again within 60 s, the same pod, Envoy never restarted.
    let recovered = wait_until(
        "the pod Ready again",
        Duration::from_secs(60),
        Duration::from_secs(1),
        || {
            let p = the_pod("app=broker")?;
            Ok((pod_ready(&p)
                && container_status(&p, "broker")["restartCount"]
                    .as_i64()
                    .unwrap_or(0)
                    > broker_restarts)
                .then_some(p))
        },
        || "not Ready".to_string(),
    )?;
    let broker_status = container_status(&recovered, "broker");
    ensure!(
        broker_status["restartCount"].as_i64().unwrap_or(0) > broker_restarts && !broker_status["lastState"]["terminated"].is_null(),
        "the broker container's restartCount/lastState.terminated do not show the kill: {broker_status}"
    );
    ensure!(
        uid(&recovered) == uid(&pod),
        "the pod was replaced instead of the container restarting"
    );
    ensure!(
        container_status(&recovered, "envoy")["restartCount"]
            .as_i64()
            .unwrap_or(0)
            == envoy_restarts,
        "Envoy restarted during the outage"
    );
    let (status, body) = http_status(
        &format!("http://127.0.0.1:{}/healthz", http.local_port),
        Duration::from_secs(10),
    )?;
    ensure!(
        status == 200,
        "/healthz through Envoy after the recovery: {status} {body}"
    );
    restore.finish()
}

// ---------- unsupported_position ----------

fn unsupported_rows(admin: &support::AdminSession) -> Result<Vec<Value>> {
    let body: Value = reqwest::blocking::Client::new()
        .get(format!(
            "{}/admin/egress-events?reason=unsupported_position&limit=100",
            admin.addr
        ))
        .bearer_auth(&admin.token)
        .timeout(Duration::from_secs(20))
        .send()
        .context("GET /admin/egress-events")?
        .error_for_status()?
        .json()?;
    Ok(body["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["entry"] == "echo-pos-json")
        .cloned()
        .collect())
}

#[test]
fn unsupported_position_is_reported_for_a_json_body_entry() -> Result<()> {
    if skipped() {
        return Ok(());
    }
    ensure_control_plane()?;
    let admin = admin_session("envoy-dp-admin", "envoy-dp-admin-password-1")?;
    let before: Vec<String> = unsupported_rows(&admin)?
        .iter()
        .map(Value::to_string)
        .collect();

    let script = format!(
        r#"T=$(cat /var/run/kubeclaw/token)
echo JSON_BEGIN; curl -s -w ' [%{{http_code}}]' -H "x-kubeclaw-token: $T" -H 'content-type: application/json' -d '{{"keep":1}}' "{BROKER}/echo-pos-json/anything"; echo; echo JSON_END"#
    );
    let logs = run_probe("envoy-dp-json", &["echo-pos-json"], &script)?;
    ensure!(
        logs.contains(&format!("{REFUSAL} [403]")),
        "a json_body entry must answer 403 `{REFUSAL}`: {logs}"
    );

    let row = wait_until(
        "an unsupported_position event for echo-pos-json",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || {
            Ok(unsupported_rows(&admin)?
                .into_iter()
                .find(|r| !before.contains(&r.to_string())))
        },
        || format!("{:?}", unsupported_rows(&admin)),
    )?;
    ensure!(
        row["reason"] == "unsupported_position" && row["entry"] == "echo-pos-json",
        "{row}"
    );
    Ok(())
}
