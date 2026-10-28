//! e2e for M2d part 3 (CIDR-scoped egress, spec §4's matrix). Reuses the
//! `range-probe` Range catalog entry from `e2e/manifests/broker.yaml`.
//!
//! Adaptation from the task-6 brief: the brief's draft assumed the
//! in-range target was a `hostNetwork` pod (`e2e/manifests/range-target.yaml`)
//! reached at the node's own `InternalIP`. That approach was rejected before
//! this file was written (see `5822281`'s commit message and
//! `e2e/cluster-up.sh`'s own comment): Cilium classifies the node's own
//! address as `reserved:host`, an identity that outranks any CIDR identity,
//! so a NetworkPolicy `ipBlock` never matches traffic to it -- verified live
//! from inside the broker pod. What's actually deployed is a plain Docker
//! container, `range-target-ext`, started by `cluster-up.sh` directly (NOT
//! a Kubernetes object) on the minikube profile's own docker bridge at a
//! fixed address, `192.168.58.10:18080`, running `mccutchen/go-httpbin`.
//! There is no `node_ip()` helper here (deliberately -- the node's own
//! address must NEVER be used as the in-range reachable target, see
//! `range_target_ip()`'s doc comment below for why); `range_target_ip()`
//! derives the container's real address from `docker inspect` instead of
//! hard-coding it, so a moved fixture fails loudly rather than probing the
//! wrong address silently.

mod support;

use support::kubectl_cmd;

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use kubeclaw_broker::{CredentialId, KeyRing};

const NAMESPACE: &str = "kubeclaw-e2e";
const SIGNING_KID: &str = "e2e-kid-1";
const RANGE_ENTRY: &str = "range-probe";
const RANGE_PORT: u16 = 18080;
const RANGE_TARGET_CONTAINER: &str = "range-target-ext";
// Restored value of KUBECLAW_INTERNAL_RANGES on the live broker Deployment
// (`e2e/manifests/broker.yaml`) -- minikube/kubeadm's default pod and
// service CIDRs for this cluster, deliberately disjoint from
// 192.168.58.0/24 so `range-probe` can load at all (spec E6).
const INTERNAL_RANGES: &str = "10.244.0.0/16,10.96.0.0/12";

fn kubectl(args: &[&str]) -> Result<String> {
    support::kubectl(args)
}

fn write_temp_file(bytes: &[u8]) -> Result<std::path::PathBuf> {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-range-keyring-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, bytes).context("failed to write the keyring to a temp file")?;
    Ok(path)
}

fn pid_is_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Same cross-process guard as `egress.rs`'s own `bring_up_broker` -- same
/// fixed lock file path, so the two files correctly serialise against each
/// other even when `cargo test` runs their binaries concurrently.
fn acquire_bringup_lock() -> Result<()> {
    static LOCK: OnceLock<std::fs::File> = OnceLock::new();
    if LOCK.get().is_some() {
        return Ok(());
    }
    let path = std::env::temp_dir().join("kubeclaw-e2e-bringup.lock");
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut f) => {
            let _ = write!(f, "{}", std::process::id());
            let _ = LOCK.set(f);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let holder = std::fs::read_to_string(&path).unwrap_or_default();
            let holder_pid = holder.trim();
            let stale = holder_pid
                .parse::<u32>()
                .map(|pid| !pid_is_alive(pid))
                .unwrap_or(false);
            if stale {
                let _ = std::fs::remove_file(&path);
                return acquire_bringup_lock();
            }
            bail!(
                "HARNESS_BROKEN: another e2e test process (pid {holder_pid}) already holds the \
                 bring-up lock at {path} - see egress.rs's identical guard for the full explanation.",
                path = path.display()
            );
        }
        Err(e) => Err(e).context("failed to create the e2e bring-up lock file"),
    }
}

fn bring_up_broker() -> Result<KeyRing> {
    acquire_bringup_lock()?;
    let keyring = KeyRing::generate(SIGNING_KID);
    let keyring_json = keyring
        .to_json()
        .context("failed to serialise the freshly generated KeyRing")?;
    let path = write_temp_file(keyring_json.as_bytes())?;
    let _ = kubectl_cmd()
        .args([
            "delete",
            "secret",
            "broker-signing-key",
            "-n",
            NAMESPACE,
            "--ignore-not-found",
        ])
        .output();
    let status = kubectl_cmd()
        .args([
            "create",
            "secret",
            "generic",
            "broker-signing-key",
            "-n",
            NAMESPACE,
            "--from-file",
            &format!("keyring.json={}", path.display()),
        ])
        .status()
        .context("failed to spawn kubectl create secret")?;
    let _ = std::fs::remove_file(&path);
    if !status.success() {
        bail!("kubectl create secret broker-signing-key failed");
    }
    kubectl(&["-n", NAMESPACE, "rollout", "restart", "deployment/broker"])
        .context("failed to restart the broker Deployment after reseeding its signing key")?;
    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "status",
        "deployment/broker",
        "--timeout=120s",
    ])
    .context("broker never became ready after its signing-key Secret was seeded")?;
    Ok(keyring)
}

fn keyring() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        bring_up_broker().expect("failed to bring up the broker for range_egress.rs")
    })
}

fn mint(credentials: &[&str]) -> Result<String> {
    let creds: Vec<CredentialId> = credentials
        .iter()
        .map(|c| CredentialId(c.to_string()))
        .collect();
    keyring().mint(
        "range-probe-workload",
        "e2e-principal",
        &creds,
        Duration::from_secs(60),
    )
}

/// `range-target-ext`'s address, derived live from docker rather than
/// hard-coded — `cluster-up.sh` fixes it at `--ip 192.168.58.10`, but
/// deriving it means this test fails with a clear message if the fixture
/// ever moves, instead of silently probing the wrong address. NOT the
/// node's own `InternalIP`: this range entry's approved cidr contains the
/// node address too (both are on 192.168.58.0/24), but Cilium classifies
/// the node's own address as `reserved:host`, an identity that outranks
/// any CIDR identity, so a NetworkPolicy `ipBlock` never matches traffic to
/// it — verified live from inside the broker pod (a bridge address was
/// reachable under `broker-egress`'s ipBlock while the node address was
/// not). That's why the fixture is a plain container on the bridge, not a
/// hostNetwork pod, and why this function must return the container's
/// address, never the node's.
fn range_target_ip() -> Result<String> {
    let out = Command::new("docker")
        .args([
            "inspect",
            "-f",
            "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
            RANGE_TARGET_CONTAINER,
        ])
        .output()
        .context("failed to spawn docker inspect - is docker on PATH?")?;
    if !out.status.success() {
        bail!(
            "HARNESS_BROKEN: docker inspect {RANGE_TARGET_CONTAINER} failed ({}): {} - is the \
             range-target-ext container running? (cluster-up.sh starts it; it is not a \
             Kubernetes object, so `kubectl` can't see it)",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let ip = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if ip.is_empty() {
        bail!(
            "HARNESS_BROKEN: docker inspect {RANGE_TARGET_CONTAINER} returned no IP address - \
             the container may exist but not be attached to the profile's bridge network"
        );
    }
    Ok(ip)
}

fn postgres_cluster_ip() -> Result<String> {
    let out = kubectl(&[
        "get",
        "svc",
        "postgres",
        "-n",
        NAMESPACE,
        "-o",
        "jsonpath={.spec.clusterIP}",
    ])?;
    let ip = out.trim().to_string();
    if ip.is_empty() {
        bail!("HARNESS_BROKEN: postgres Service has no ClusterIP");
    }
    Ok(ip)
}

// ---------- curl probe Job: sends one GET through the broker with an
// optional token, reports the broker's HTTP status code ----------

/// The raw script `sh -c` receives (one definition for the Job and the standing-pod exec).
fn probe_script(url: &str, token: Option<&str>) -> String {
    let header_flag = token
        .map(|t| format!("-H 'x-kubeclaw-token: {t}'"))
        .unwrap_or_default();
    format!(
        "curl -s -o /dev/null -w 'STATUS=%{{http_code}}\n' --max-time 10 {header_flag} '{url}'; true"
    )
}

/// The standing probe pod's spec: the Job pod's labels and restricted DNS.
fn probe_spec() -> support::ProbeSpec {
    support::ProbeSpec::curl(&[("kubeclaw.io/workload", "true")], true)
}

fn probe_manifest(name: &str, url: &str, token: Option<&str>) -> String {
    let script = support::yaml_dq(&probe_script(url, token));
    format!(
        r#"apiVersion: batch/v1
kind: Job
metadata:
  name: {name}
  namespace: {NAMESPACE}
  labels:
    kubeclaw.io/workload: "true"
spec:
  backoffLimit: 0
  activeDeadlineSeconds: 60
  ttlSecondsAfterFinished: 300
  template:
    metadata:
      labels:
        kubeclaw.io/workload: "true"
    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      dnsPolicy: "None"
      dnsConfig:
        nameservers: ["10.96.0.53"]
      containers:
        - name: probe
          image: curlimages/curl:8.10.1
          command: ["/bin/sh", "-c", "{script}"]
"#
    )
}

#[derive(Debug, PartialEq, Eq)]
enum JobOutcome {
    Succeeded,
    Failed,
    TimedOut,
}

fn delete_if_exists(kind: &str, name: &str) {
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

fn kubectl_apply(yaml: &str) -> Result<()> {
    let mut child = kubectl_cmd()
        .args(["apply", "-n", NAMESPACE, "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn kubectl apply")?;
    child
        .stdin
        .take()
        .expect("stdin was piped")
        .write_all(yaml.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "kubectl apply failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

fn wait_for_job(name: &str, timeout: Duration) -> Result<JobOutcome> {
    let deadline = Instant::now() + timeout;
    loop {
        let json = kubectl(&["get", "job", name, "-n", NAMESPACE, "-o", "json"])?;
        let v: serde_json::Value = serde_json::from_str(&json)?;
        if v["status"]["succeeded"].as_i64().unwrap_or(0) >= 1 {
            return Ok(JobOutcome::Succeeded);
        }
        if v["status"]["failed"].as_i64().unwrap_or(0) >= 1 {
            return Ok(JobOutcome::Failed);
        }
        if Instant::now() >= deadline {
            return Ok(JobOutcome::TimedOut);
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn job_logs(name: &str) -> Result<String> {
    kubectl(&["logs", &format!("job/{name}"), "-n", NAMESPACE])
}

fn probe_status_code(job_name: &str, url: &str, token: Option<&str>) -> Result<u16> {
    let logs = support::probe(&probe_spec(), &probe_script(url, token), &[], || {
        delete_if_exists("job", job_name);
        kubectl_apply(&probe_manifest(job_name, url, token))?;
        let outcome = wait_for_job(job_name, Duration::from_secs(30))?;
        assert_ne!(
            outcome,
            JobOutcome::TimedOut,
            "HARNESS_BROKEN: probe Job {job_name} never completed"
        );
        job_logs(job_name)
    })?;
    logs.lines()
        .find_map(|l| l.strip_prefix("STATUS="))
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| {
            anyhow!("HARNESS_BROKEN: probe {job_name} produced no STATUS= line: {logs}")
        })
}

fn broker_url(path: &str) -> String {
    format!("http://broker.{NAMESPACE}.svc.cluster.local:8443{path}")
}

/// The raw script `sh -c` receives for `probe_status_and_body`.
fn body_probe_script(url: &str, token: Option<&str>) -> String {
    let header_flag = token
        .map(|t| format!("-H 'x-kubeclaw-token: {t}'"))
        .unwrap_or_default();
    format!(
        "curl -s -w '\nSTATUS=%{{http_code}}\n' --max-time 10 {header_flag} '{url}'; true"
    )
}

/// Same as `probe_status_code`, but also captures the response body (up to
/// its first line, which is all the happy-path content check below needs)
/// so a 2xx can be tied to the fixture that actually produced it, not just
/// trusted at face value.
fn probe_status_and_body(job_name: &str, url: &str, token: Option<&str>) -> Result<(u16, String)> {
    let script = body_probe_script(url, token);
    let logs = support::probe(&probe_spec(), &script, &[], || {
        probe_body_job_logs(job_name, &script)
    })?;
    parse_status_and_body(job_name, &logs)
}

/// The Job path of `probe_status_and_body`: runs the probe Job to completion and returns its log.
fn probe_body_job_logs(job_name: &str, script: &str) -> Result<String> {
    delete_if_exists("job", job_name);
    let script = support::yaml_dq(script);
    let manifest = format!(
        r#"apiVersion: batch/v1
kind: Job
metadata:
  name: {job_name}
  namespace: {NAMESPACE}
  labels:
    kubeclaw.io/workload: "true"
spec:
  backoffLimit: 0
  activeDeadlineSeconds: 60
  ttlSecondsAfterFinished: 300
  template:
    metadata:
      labels:
        kubeclaw.io/workload: "true"
    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      dnsPolicy: "None"
      dnsConfig:
        nameservers: ["10.96.0.53"]
      containers:
        - name: probe
          image: curlimages/curl:8.10.1
          command: ["/bin/sh", "-c", "{script}"]
"#
    );
    kubectl_apply(&manifest)?;
    let outcome = wait_for_job(job_name, Duration::from_secs(30))?;
    assert_ne!(
        outcome,
        JobOutcome::TimedOut,
        "HARNESS_BROKEN: probe Job {job_name} never completed"
    );
    job_logs(job_name)
}

fn parse_status_and_body(job_name: &str, logs: &str) -> Result<(u16, String)> {
    let status: u16 = logs
        .lines()
        .find_map(|l| l.strip_prefix("STATUS="))
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| {
            anyhow!("HARNESS_BROKEN: probe {job_name} produced no STATUS= line: {logs}")
        })?;
    let body = logs
        .lines()
        .filter(|l| !l.starts_with("STATUS="))
        .collect::<Vec<_>>()
        .join("\n");
    Ok((status, body))
}

// ---------- assertions ----------

#[test]
fn in_range_and_allowed_port_succeeds() -> Result<()> {
    let ip = range_target_ip()?;
    let token = mint(&[RANGE_ENTRY])?;
    let (status, body) = probe_status_and_body(
        "range-in-range-ok",
        &broker_url(&format!("/{RANGE_ENTRY}/{ip}:{RANGE_PORT}/get")),
        Some(&token),
    )?;
    assert_eq!(
        status, 200,
        "an approved address/port with a valid token must succeed"
    );
    // Not just a bare 2xx: go-httpbin's `/get` echoes the request's `url`
    // field back verbatim, naming the exact address/port it was reached
    // on -- proving this 200 actually came from range-target-ext and not
    // some other route that happens to return 2xx.
    let expected_url_fragment = format!("{ip}:{RANGE_PORT}/get");
    assert!(
        body.contains(&expected_url_fragment),
        "response body doesn't look like it came from range-target-ext (expected to contain {expected_url_fragment:?}): {body}"
    );
    Ok(())
}

#[test]
fn in_range_but_unlisted_port_is_denied() -> Result<()> {
    let ip = range_target_ip()?;
    let token = mint(&[RANGE_ENTRY])?;
    let status = probe_status_code(
        "range-bad-port",
        &broker_url(&format!("/{RANGE_ENTRY}/{ip}:9999/get")),
        Some(&token),
    )?;
    assert_eq!(
        status, 403,
        "a port outside the entry's ports list must be denied"
    );
    Ok(())
}

#[test]
fn out_of_range_address_is_denied() -> Result<()> {
    // 10.96.0.1 is not inside 192.168.58.0/24 (range-probe's cidr).
    let token = mint(&[RANGE_ENTRY])?;
    let status = probe_status_code(
        "range-out-of-range",
        &broker_url(&format!("/{RANGE_ENTRY}/10.96.0.1:{RANGE_PORT}/get")),
        Some(&token),
    )?;
    assert_eq!(
        status, 403,
        "an address outside the entry's cidr must be denied"
    );
    Ok(())
}

#[test]
fn missing_or_wrong_token_is_denied() -> Result<()> {
    let ip = range_target_ip()?;
    let no_token_status = probe_status_code(
        "range-no-token",
        &broker_url(&format!("/{RANGE_ENTRY}/{ip}:{RANGE_PORT}/get")),
        None,
    )?;
    assert_eq!(
        no_token_status, 401,
        "no token on a Range route must be unauthorized"
    );

    let wrong_token = mint(&["echo-passthrough"])?; // a real, valid token — for a different entry
    let wrong_status = probe_status_code(
        "range-wrong-token",
        &broker_url(&format!("/{RANGE_ENTRY}/{ip}:{RANGE_PORT}/get")),
        Some(&wrong_token),
    )?;
    assert_eq!(
        wrong_status, 403,
        "a token not naming this entry must be forbidden"
    );

    // Positive control, in the same test: the same address/port with the
    // right token succeeds — otherwise "denied" here could just mean
    // "everything is broken".
    let right_token = mint(&[RANGE_ENTRY])?;
    let ok_status = probe_status_code(
        "range-right-token-control",
        &broker_url(&format!("/{RANGE_ENTRY}/{ip}:{RANGE_PORT}/get")),
        Some(&right_token),
    )?;
    assert_eq!(ok_status, 200);
    Ok(())
}

/// Existing single-host entries still work — the control proving this
/// feature didn't regress the pre-existing routing path, and that a
/// credential-free Host entry still needs no token. Only checks the status
/// code, not response content (unlike the Range happy path, which also
/// checks the body) — that's deliberate, not an oversight: this is a
/// pre-existing, already-proven route acting purely as a regression
/// control for this feature, not a new code path this task needs to
/// characterise in depth.
#[test]
fn existing_host_entry_still_works() -> Result<()> {
    let status = probe_status_code(
        "range-host-control",
        &broker_url("/echo-passthrough/get"),
        None,
    )?;
    assert_eq!(status, 200);
    Ok(())
}

/// The live cluster's real Postgres ClusterIP, dialed through the approved
/// range's own port, is denied end to end — proving containment against a
/// genuine, live, security-relevant address rather than a synthetic one.
///
/// This does NOT exercise a separate "internal deny-list" check at request
/// time — there isn't one. `resolve_range_destination` (the per-request
/// path) only checks the entry's own `cidr`/`ports`; `KUBECLAW_INTERNAL_RANGES`
/// and `Catalog::validate_ranges` run once, at catalog load, not per
/// request. Postgres's ClusterIP is denied here for the exact same reason
/// `out_of_range_address_is_denied` is denied: it is outside `range-probe`'s
/// own cidr (192.168.58.0/24). What this test adds beyond that one is the
/// containment claim that matters most in practice — that the one address
/// an attacker would most want to reach through an approved range is, in
/// fact, refused, not a synthetic address chosen only for cleanliness.
#[test]
fn postgres_cluster_ip_is_denied() -> Result<()> {
    let pg_ip = postgres_cluster_ip()?;
    let token = mint(&[RANGE_ENTRY])?;
    let status = probe_status_code(
        "range-postgres-denied",
        &broker_url(&format!("/{RANGE_ENTRY}/{pg_ip}:{RANGE_PORT}/get")),
        Some(&token),
    )?;
    assert_eq!(
        status, 403,
        "the live cluster's Postgres ClusterIP must be denied"
    );
    Ok(())
}

/// echo-upstream's own `readinessProbe` (`e2e/manifests/echo-upstream.yaml`,
/// `httpGet /get` every `periodSeconds: 3`, forever, not just at startup)
/// hits `/get` continuously in the background on this live, shared
/// cluster — verified live: `kubectl logs deployment/echo-upstream` shows a
/// `user_agent=kube-probe/1.35` line roughly every 3 seconds regardless of
/// what this test does. A raw line-count diff over the several seconds this
/// test's own Jobs take to run is swamped by that noise (observed: a delta
/// of 24, not the expected 0/1). Counting only lines that are NOT a
/// `kube-probe` hit isolates real client traffic (our probe Jobs use
/// `curlimages/curl`, `user_agent=curl/8.10.1`) from that background noise.
fn non_probe_hit_count(logs: &str) -> usize {
    logs.lines().filter(|l| !l.contains("kube-probe")).count()
}

/// Unreadable logs must fail the test with their cause, never read as a hit count. Observed: with the
/// pod's log file gone from the node, `kubectl logs` exits 0 and prints the error as its only line, which
/// counted as one "hit". The readiness probe logs every 3 s, so readable logs always hold a kube-probe line.
fn echo_upstream_non_probe_hits() -> Result<usize> {
    let logs = kubectl(&["logs", "deployment/echo-upstream", "-n", NAMESPACE])
        .context("reading echo-upstream's logs to count hits")?;
    ensure!(
        logs.contains("kube-probe"),
        "echo-upstream's logs are unreadable (no kube-probe line): {}",
        logs.lines().next().unwrap_or("<empty>")
    );
    Ok(non_probe_hit_count(&logs))
}

/// A redirect from the in-range upstream naming an in-cluster address must
/// be surfaced to the caller unfollowed, and the broker must never dial the
/// named internal target (spec E14). `range-target-ext` runs
/// `mccutchen/go-httpbin`, whose `/redirect-to?url=...&status_code=...`
/// endpoint answers exactly the `Location:`-bearing 3xx this test needs —
/// verified live (`curl http://192.168.58.10:18080/redirect-to?...` returns
/// `302 Found` with the requested `Location`) — so no new upstream fixture
/// was needed.
#[test]
fn a_redirect_to_an_internal_address_is_not_followed() -> Result<()> {
    let ip = range_target_ip()?;
    let token = mint(&[RANGE_ENTRY])?;

    let hits_before = echo_upstream_non_probe_hits()?;

    let target = format!("http://echo-upstream.{NAMESPACE}.svc.cluster.local:8080/get");
    let redirect_url = broker_url(&format!(
        "/{RANGE_ENTRY}/{ip}:{RANGE_PORT}/redirect-to?url={}&status_code=302",
        urlencoding_minimal(&target)
    ));
    let status = probe_status_code("range-redirect", &redirect_url, Some(&token))?;
    assert_eq!(
        status, 302,
        "the broker must return the upstream's 3xx unfollowed"
    );

    let hits_after_redirect = echo_upstream_non_probe_hits()?;
    assert_eq!(
        hits_after_redirect, hits_before,
        "echo-upstream saw a real (non-kube-probe) hit after the redirect probe -- the broker may have followed the redirect"
    );

    // Positive control, run AFTER the assertion above (not before): prove
    // the non-probe hit count actually detects a real hit at all, by making
    // one now and confirming it moves. Without this, "no new hit" above
    // could just mean the counting technique itself is broken.
    let control_status = probe_status_code(
        "range-redirect-control-hit",
        &broker_url("/echo-passthrough/get"),
        None,
    )?;
    assert_eq!(control_status, 200);
    let hits_after_control = echo_upstream_non_probe_hits()?;
    assert_eq!(
        hits_after_control,
        hits_before + 1,
        "HARNESS_BROKEN: the non-probe-hit-count technique didn't detect the control's own real hit, so it can't be trusted to have detected an absent one either"
    );
    Ok(())
}

/// Minimal percent-encoding for the two characters (`:`, `/`) this test's
/// query value needs -- avoids adding a `url`/`percent-encoding` dev-dependency
/// to the e2e crate for a single call site.
fn urlencoding_minimal(s: &str) -> String {
    s.replace(':', "%3A").replace('/', "%2F")
}

/// RAII guard: as long as one of these is alive, `KUBECLAW_INTERNAL_RANGES`
/// is (or is about to be) unset on the shared `deployment/broker`. Fix
/// round 1: the original version of this test called a plain closure named
/// `restore` at two specific points in the happy path, but every fallible
/// step between "the env var is unset" and the first such call (a `kubectl
/// get pods -o json`, a `serde_json::from_str`, two `.ok_or_else` chains)
/// used `?` -- a transient `kubectl` blip, an unexpected pod-list shape, or
/// a panic in that window returned/unwound past both call sites and left
/// the shared cluster's broker crash-looping with no declared internal
/// ranges. `Drop::drop` cannot be skipped by `?` or a panic (short of
/// `abort`), so restoration now happens there unconditionally; `restore()`
/// is `pub(self)`-idempotent (`restored` flag) so the explicit calls this
/// test still makes at its two natural checkpoints -- once it can prove
/// fail-closed triggered, and once more before the final positive-control
/// probe -- don't double up with the `Drop`-time call.
struct RestoreInternalRanges {
    restored: bool,
}

impl RestoreInternalRanges {
    fn restore(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        let _ = kubectl(&[
            "-n",
            NAMESPACE,
            "set",
            "env",
            "deployment/broker",
            &format!("KUBECLAW_INTERNAL_RANGES={INTERNAL_RANGES}"),
        ]);
        let _ = kubectl(&[
            "-n",
            NAMESPACE,
            "rollout",
            "status",
            "deployment/broker",
            "--timeout=60s",
        ]);
    }
}

impl Drop for RestoreInternalRanges {
    fn drop(&mut self) {
        self.restore();
    }
}

/// The broker must refuse to start (never become Ready) if its catalog has
/// a Range entry and KUBECLAW_INTERNAL_RANGES is unset -- and must recover
/// once it's set again. This test mutates the shared broker Deployment's
/// env directly; `RestoreInternalRanges`'s `Drop` impl is what makes
/// restoration unconditional, covering the `?`-early-return paths below as
/// well as the explicit checkpoints and a panic.
///
/// This is the one case from the matrix the task's author demonstrated
/// manually rather than leaving purely as manual evidence: it is
/// disruptive (it really does take the shared broker Deployment down for
/// the couple of the test's own duration) but it restores and verifies
/// health in every path below, so it's encoded as a real regression test
/// rather than left undocumented.
#[test]
fn broker_refuses_to_start_without_declared_internal_ranges() -> Result<()> {
    let _ring = keyring(); // ensure the broker is already up before we break it

    kubectl(&[
        "-n",
        NAMESPACE,
        "set",
        "env",
        "deployment/broker",
        "KUBECLAW_INTERNAL_RANGES-",
    ])
    .context("failed to unset KUBECLAW_INTERNAL_RANGES")?;
    // From this point on the shared broker Deployment is intentionally
    // broken, so every exit from here -- `?`, `bail!`, a panic, or falling
    // off the end of the function -- must restore it. Created immediately
    // after the unset succeeds, before any other fallible step.
    let mut guard = RestoreInternalRanges { restored: false };

    // Expect this to time out or fail -- the broker must never report Ready.
    let rollout = kubectl_cmd()
        .args([
            "-n",
            NAMESPACE,
            "rollout",
            "status",
            "deployment/broker",
            "--timeout=30s",
        ])
        .status();
    let never_ready = rollout.map(|s| !s.success()).unwrap_or(true);
    if !never_ready {
        guard.restore();
        bail!("the broker became Ready with no declared internal ranges and a Range entry present -- fail-closed did not trigger");
    }

    // `.items[0]` would be unreliable here: because the new (crash-looping)
    // pod never becomes Ready, the OLD, still-healthy pod is never
    // terminated either (a blocked rolling update keeps both around) --
    // verified live, reproducing this exact scenario by hand: the original
    // draft's `.items[0]` picked up the OLD pod's normal "listening on
    // 0.0.0.0:8443" log instead of the new pod's crash, making this
    // assertion fail for the wrong reason (looks like "fail-closed didn't
    // log the right error" when it's really "we read the wrong pod").
    // Sorting by creation timestamp and taking the newest is the standard,
    // reliable way to pick the pod this env change actually produced.
    let pods_json = kubectl(&[
        "get",
        "pods",
        "-n",
        NAMESPACE,
        "-l",
        "app=broker",
        "-o",
        "json",
    ])?;
    let pods: serde_json::Value = serde_json::from_str(&pods_json)
        .context("HARNESS_BROKEN: broker pod list was not valid JSON")?;
    let newest = pods["items"]
        .as_array()
        .into_iter()
        .flatten()
        .max_by_key(|p| {
            p["metadata"]["creationTimestamp"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .ok_or_else(|| anyhow!("HARNESS_BROKEN: no pod matching app=broker found at all"))?;
    let pod = newest["metadata"]["name"]
        .as_str()
        .ok_or_else(|| anyhow!("HARNESS_BROKEN: newest broker pod had no metadata.name"))?
        .to_string();
    let pod_logs = kubectl(&["logs", &pod, "-n", NAMESPACE]).unwrap_or_default();
    let saw_expected_error = pod_logs.contains("KUBECLAW_INTERNAL_RANGES");

    guard.restore();

    assert!(
        saw_expected_error,
        "expected the broker's crash log to mention KUBECLAW_INTERNAL_RANGES, got: {pod_logs}"
    );

    // Positive control: with the setting restored, the broker starts fine
    // and a normal request succeeds again.
    let status = probe_status_code(
        "range-restart-control",
        &broker_url("/echo-passthrough/get"),
        None,
    )?;
    assert_eq!(
        status, 200,
        "the broker must recover once KUBECLAW_INTERNAL_RANGES is restored"
    );
    Ok(())
}

/// Non-cluster: the Job's `sh -c` argument is exactly the raw script the standing-pod exec path sends.
#[test]
fn job_script_equals_the_exec_script() {
    let m: serde_yaml::Value = serde_yaml::from_str(&probe_manifest("n", "http://b:8443/x", Some("tok"))).unwrap();
    assert_eq!(m["spec"]["template"]["spec"]["containers"][0]["command"][2].as_str().unwrap(), probe_script("http://b:8443/x", Some("tok")));
}

/// Non-cluster: the body probe Job's `sh -c` argument is exactly the raw script the exec path sends.
#[test]
fn body_job_script_equals_the_exec_script() {
    let script = body_probe_script("http://b:8443/x", Some("tok"));
    assert!(script.contains("-w '\nSTATUS="));
    // probe_body_job_logs applies the manifest; assert the escape round-trip it uses
    let doc = format!("command: [\"/bin/sh\", \"-c\", \"{}\"]\n", support::yaml_dq(&script));
    let v: serde_yaml::Value = serde_yaml::from_str(&doc).unwrap();
    assert_eq!(v["command"][2].as_str().unwrap(), script);
}
