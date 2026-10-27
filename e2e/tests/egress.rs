mod support;

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;

use kubeclaw_broker::{CredentialId, KeyRing};
use support::kubectl_cmd;

const NAMESPACE: &str = "kubeclaw-e2e";
const SIGNING_KID: &str = "e2e-kid-1";
const REAL_SECRET: &str = "upstream-secret-abc123";
// Matches `reference/tool-http-get/src/main.rs`'s `BASE_URL_ENV` exactly -
// the brief's original `TOOL_BASE_URL` doesn't exist in the shipped tool.
const BASE_URL_ENV: &str = "HTTP_GET_BASE_URL";

// ---------- kubectl helpers ----------

fn kubectl(args: &[&str]) -> Result<String> {
    let out = kubectl_cmd()
        .args(args)
        .output()
        .context("failed to spawn kubectl - is it on PATH?")?;
    if !out.status.success() {
        bail!(
            "kubectl {:?} failed ({}): {}",
            args,
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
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
        .write_all(yaml.as_bytes())
        .context("failed to write manifest to kubectl stdin")?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "kubectl apply failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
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

fn create_token_secret(secret_name: &str, token: &str) -> Result<()> {
    delete_if_exists("secret", secret_name);
    let status = kubectl_cmd()
        .args([
            "create",
            "secret",
            "generic",
            secret_name,
            "-n",
            NAMESPACE,
            "--from-literal",
            &format!("token={token}"),
        ])
        .status()
        .context("failed to spawn kubectl create secret")?;
    if !status.success() {
        bail!("kubectl create secret {secret_name} failed");
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum JobOutcome {
    Succeeded,
    Failed,
    TimedOut,
}

fn wait_for_job(name: &str, timeout: Duration) -> Result<JobOutcome> {
    let deadline = Instant::now() + timeout;
    loop {
        let json = kubectl(&["get", "job", name, "-n", NAMESPACE, "-o", "json"])?;
        let v: serde_json::Value = serde_json::from_str(&json).context(
            "job status was not valid JSON - kubectl/apiserver problem, not a test result",
        )?;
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

// ---------- feeding stdin to a shell-less container ----------
//
// tool-http-get:e2e is built FROM gcr.io/distroless/static-debian12:nonroot
// (Task 11's deliberate hardening: no shell, no package manager) - verified
// directly against this cluster, `/bin/sh -c "echo ... | tool"` (the
// approach this test originally used) fails with
// "exec: \"/bin/sh\": stat /bin/sh: no such file or directory" for every
// tool Job. The tool's real, unchanged contract still reads JSON from
// stdin, so the Job manifests set `stdin: true, stdinOnce: true` and this
// test process feeds the invocation itself via `kubectl attach -i`, exactly
// as a human would with `kubectl attach -i <pod>` - once we close our end
// of the pipe the container sees EOF and proceeds.

fn wait_for_pod_running(job_name: &str, timeout: Duration) -> Result<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let json = kubectl(&[
            "get",
            "pods",
            "-n",
            NAMESPACE,
            "-l",
            &format!("job-name={job_name}"),
            "-o",
            "json",
        ])?;
        let v: serde_json::Value = serde_json::from_str(&json).context(
            "pod list was not valid JSON - kubectl/apiserver problem, not a test result",
        )?;
        if let Some(items) = v["items"].as_array() {
            for item in items {
                if item["status"]["phase"].as_str() == Some("Running") {
                    if let Some(name) = item["metadata"]["name"].as_str() {
                        return Ok(name.to_string());
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "HARNESS_BROKEN: no pod for job {job_name} reached Running within {timeout:?} - \
                 can't feed it stdin, so nothing downstream can be attributed to the tool or broker"
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Waits for the Job's pod to be Running, then attaches and writes
/// `invocation_json` to its stdin, closing our end to send EOF. The tool
/// blocks on `stdin.read_to_string()` until exactly that happens.
fn feed_stdin(job_name: &str, invocation_json: &str) -> Result<()> {
    let pod = wait_for_pod_running(job_name, Duration::from_secs(30))?;
    let mut child = kubectl_cmd()
        .args(["attach", &pod, "-n", NAMESPACE, "-i"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to spawn kubectl attach")?;
    {
        let mut stdin = child.stdin.take().expect("stdin was piped");
        stdin
            .write_all(invocation_json.as_bytes())
            .context("failed to write the invocation JSON to `kubectl attach`'s stdin")?;
        // `stdin` drops here, closing our end of the pipe - that's the EOF
        // the tool's `stdin.read_to_string()` is blocked waiting for.
    }
    // Don't hard-fail on `kubectl attach`'s own exit status: once the
    // container consumes stdin and exits, `attach` racing the container's
    // teardown can itself return a non-zero/odd status on some kubectl
    // versions. `wait_for_job` right after this call is the actual source
    // of truth for whether the tool succeeded.
    let _ = child.wait();
    Ok(())
}

// ---------- tool result parsing ----------

#[derive(Debug, Deserialize)]
struct CallToolResult {
    content: Vec<ContentBlock>,
    #[serde(rename = "isError")]
    is_error: bool,
}

#[derive(Debug, Deserialize)]
struct ContentBlock {
    text: String,
}

fn parse_result(logs: &str) -> Result<CallToolResult> {
    // The tool writes exactly one JSON object to stdout; take the last
    // non-empty line so any stray log noise doesn't break parsing.
    let last_line = logs
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .ok_or_else(|| {
            anyhow!("job produced no stdout at all - harness/tool broke before it could run")
        })?;
    serde_json::from_str(last_line)
        .with_context(|| format!("job stdout was not a CallToolResult: {last_line}"))
}

// ---------- broker signing key: generated here, never minted over HTTP ----------
//
// The broker is the one component in the system holding every plaintext
// secret, so it must not grow an HTTP route whose only job is minting
// tokens for tests - that is exactly the kind of route that survives into
// production behind a misconfigured env var. Instead this test process is
// the origin of the signing key: it generates the KeyRing, seeds it into
// the Secret the broker Deployment mounts (`e2e/manifests/broker.yaml`),
// and mints tokens from that same in-memory KeyRing afterwards. The
// deployed broker and this test share a key by construction, not by a
// runtime handoff.

fn write_temp_file(bytes: &[u8]) -> Result<std::path::PathBuf> {
    let path =
        std::env::temp_dir().join(format!("kubeclaw-e2e-keyring-{}.json", std::process::id()));
    std::fs::write(&path, bytes)
        .context("failed to write the keyring to a temp file for `kubectl create secret`")?;
    Ok(path)
}

fn create_binary_secret(secret_name: &str, key: &str, bytes: &[u8]) -> Result<()> {
    delete_if_exists("secret", secret_name);
    let path = write_temp_file(bytes)?;
    let status = kubectl_cmd()
        .args([
            "create",
            "secret",
            "generic",
            secret_name,
            "-n",
            NAMESPACE,
            "--from-file",
            &format!("{key}={}", path.display()),
        ])
        .status()
        .context("failed to spawn kubectl create secret")?;
    let _ = std::fs::remove_file(&path);
    if !status.success() {
        bail!("kubectl create secret {secret_name} failed");
    }
    Ok(())
}

/// Generates the KeyRing exactly once per test binary run (all four tests
/// share one process and one `OnceLock`, so ordinary `--test-threads`
/// concurrency within this process can never cause two seeds/rollout-waits -
/// `OnceLock::get_or_init` blocks every other caller until the first
/// finishes). What it can't see is a *second process* - e.g. an orphaned
/// test binary left running from a previous, interrupted `cargo test`
/// (killing the `cargo test` wrapper does not kill its child test binary).
/// Two such processes both reseeding `broker-signing-key` and restarting
/// the broker Deployment underneath each other's `rollout status` wait is
/// exactly the failure mode `acquire_bringup_lock` guards against.
fn keyring() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        bring_up_broker().expect("failed to seed the broker's signing key and bring it up")
    })
}

fn pid_is_alive(pid: u32) -> bool {
    // `kill -0` sends no signal; it only checks whether the pid exists and
    // is signalable by us - the standard portable liveness check.
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Cross-process guard for the concurrency failure mode above. A `OnceLock`
/// only serialises calls *within* one process; this file-based lock extends
/// that to "only one e2e bring-up across the whole host at a time", and
/// fails fast with an actionable message instead of a confusing 120s
/// `rollout status` timeout when it detects a second one. Held for the
/// life of the process (leaked into a `'static` slot) rather than released
/// once bring-up finishes, since the actual incident this defends against
/// was a second process staying alive and colliding for the *entire* test
/// run, not just during the initial seed.
fn acquire_bringup_lock() -> Result<()> {
    static LOCK: OnceLock<std::fs::File> = OnceLock::new();
    if LOCK.get().is_some() {
        return Ok(()); // already held by this process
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
                // The previous holder crashed or was killed without cleanup
                // (exactly the orphaned-process scenario this guards
                // against) - safe to reclaim, not a real concurrent run.
                let _ = std::fs::remove_file(&path);
                return acquire_bringup_lock();
            }
            bail!(
                "HARNESS_BROKEN: another e2e test process (pid {holder_pid}) already holds the \
                 bring-up lock at {path} - it is either genuinely running concurrently (never run \
                 two `cargo test` invocations against the same cluster at once) or was killed \
                 without cleanup and left an orphaned child process behind (killing `cargo test` \
                 does not kill its child `.../deps/egress-*` binary - `pkill -f deps/egress-` \
                 catches it). Confirm pid {holder_pid} is not a live e2e run, then remove {path}.",
                path = path.display()
            );
        }
        Err(e) => Err(e).context("failed to create the e2e bring-up lock file"),
    }
}

fn bring_up_broker() -> Result<KeyRing> {
    acquire_bringup_lock()?;
    let keyring = KeyRing::generate(SIGNING_KID);
    // `KeyRing` is deliberately not `Serialize` (see `token.rs`'s doc
    // comment on `KeyRingFile`) - `to_json()` is the one supported
    // serialisation path, shaped for on-disk/on-wire storage rather than
    // the in-memory representation.
    let keyring_json = keyring.to_json().context(
        "failed to serialise the freshly generated KeyRing - the broker deserialises this exact \
         format from the mounted file at startup",
    )?;
    create_binary_secret(
        "broker-signing-key",
        "keyring.json",
        keyring_json.as_bytes(),
    )?;
    // Task 10 fix (same root cause as `support::bring_up_broker_and_coordinator`,
    // whose doc comment explains it in full): the Secret above is mounted via
    // `subPath`, which kubelet never live-refreshes for an already-Running
    // Pod, so merely waiting on `rollout status` is a no-op success against a
    // broker that never re-reads the new key -- it keeps verifying tokens
    // against its old one and every mint from this fresh `keyring` fails with
    // `InvalidSignature`. This was invisible only when this function ran
    // against a truly fresh `cluster-up.sh` cluster, whose broker Pod is
    // still `ContainerCreating` the first time this runs. `rollout restart`
    // forces an actual new Pod every time, regardless of prior state.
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

/// `credentials` names must equal the catalog entry `id` they authorize
/// exactly - the broker has no separate "credential id" concept distinct
/// from the route id itself (`crates/broker/src/proxy.rs`'s fail-closed
/// check is `claims.creds.iter().any(|c| c == &entry.id)`).
fn mint(workload: &str, principal: &str, credentials: &[&str], ttl_secs: u64) -> Result<String> {
    let creds: Vec<CredentialId> = credentials
        .iter()
        .map(|c| CredentialId(c.to_string()))
        .collect();
    keyring().mint(workload, principal, &creds, Duration::from_secs(ttl_secs))
}

// ---------- assertion 1: passthrough ----------

#[test]
fn passthrough_route_reaches_echo_upstream() -> Result<()> {
    let _ring = keyring(); // brings the broker up if this is the first test to run
    delete_if_exists("job", "tool-passthrough");
    delete_if_exists("secret", "tool-passthrough-token");
    // The passthrough route needs no token at all (credential_ref is None),
    // but the Job manifest still mounts a Secret at the token path so the
    // tool's `read_token` call succeeds - content is unchecked filler.
    create_token_secret("tool-passthrough-token", "unused-on-a-passthrough-route")?;

    kubectl_apply(include_str!("../manifests/tool-job.yaml"))?;
    feed_stdin(
        "tool-passthrough",
        r#"{"tool":"http_get","arguments":{"path":"/get"},"turn_id":"e2e-passthrough","workspace":"/workspace"}"#,
    )?;

    let outcome = wait_for_job("tool-passthrough", Duration::from_secs(60))?;
    assert_eq!(
        outcome,
        JobOutcome::Succeeded,
        "passthrough tool Job did not succeed - check `kubectl logs job/tool-passthrough -n kubeclaw-e2e`"
    );

    let logs = job_logs("tool-passthrough")?;
    let result = parse_result(&logs)?;
    assert!(
        !result.is_error,
        "tool reported isError=true on the passthrough route: {logs}"
    );
    let body = &result.content.first().expect("empty content array").text;
    assert!(
        body.contains("echo-upstream"),
        "response body doesn't look like it came from echo-upstream through the broker: {body}"
    );
    Ok(())
}

// ---------- assertion 2: credentialed route stamps the header ----------

fn credentialed_job_manifest(name: &str, token_secret: &str) -> String {
    format!(
        r#"apiVersion: batch/v1
kind: Job
metadata:
  name: {name}
  namespace: {ns}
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
        - name: tool
          image: tool-http-get:e2e
          imagePullPolicy: Never
          env:
            - name: {base_url_env}
              value: "http://broker.{ns}.svc.cluster.local:8443/echo-credentialed"
          # No shell here (see e2e/manifests/tool-job.yaml's comment):
          # tool-http-get:e2e is distroless "static", no /bin/sh. The test
          # process feeds the invocation JSON via `kubectl attach -i` once
          # this pod is Running (see `feed_stdin` in this file).
          stdin: true
          stdinOnce: true
          volumeMounts:
            - name: token
              mountPath: /var/run/kubeclaw
              readOnly: true
      volumes:
        - name: token
          secret:
            secretName: {token_secret}
"#,
        name = name,
        ns = NAMESPACE,
        base_url_env = BASE_URL_ENV,
        token_secret = token_secret,
    )
}

#[test]
fn credentialed_route_stamps_the_real_secret() -> Result<()> {
    // The credential name must equal the catalog entry id ("echo-credentialed",
    // see e2e/manifests/broker.yaml) - there is no separate credential id.
    let token = mint(
        "tool-credentialed",
        "e2e-principal",
        &["echo-credentialed"],
        60,
    )?;
    create_token_secret("tool-credentialed-token", &token)?;
    delete_if_exists("job", "tool-credentialed");

    let manifest = credentialed_job_manifest("tool-credentialed", "tool-credentialed-token");
    kubectl_apply(&manifest)?;
    feed_stdin(
        "tool-credentialed",
        r#"{"tool":"http_get","arguments":{"path":"/headers"},"turn_id":"e2e-credentialed","workspace":"/workspace"}"#,
    )?;

    let outcome = wait_for_job("tool-credentialed", Duration::from_secs(60))?;
    assert_eq!(
        outcome,
        JobOutcome::Succeeded,
        "credentialed tool Job did not succeed"
    );

    let logs = job_logs("tool-credentialed")?;
    let result = parse_result(&logs)?;
    assert!(
        !result.is_error,
        "tool reported isError=true on the credentialed route: {logs}"
    );
    let body = &result.content.first().expect("empty content array").text;

    assert!(
        body.to_lowercase().contains(&REAL_SECRET.to_lowercase()),
        "echo-upstream never saw the stamped credential header - broker did not inject it: {body}"
    );
    assert!(
        !token.contains(REAL_SECRET),
        "the capability token itself contains the plaintext secret - the workload held it, which the design forbids"
    );
    assert!(
        !manifest.contains(REAL_SECRET),
        "the Job manifest we generated contains the plaintext secret - it never should"
    );
    Ok(())
}

// ---------- assertion 3: egress to a non-catalogued host is denied ----------

const PROBE_SCRIPT: &str = "set -x; curl -s -o /dev/null -w 'BROKER_EXIT=%{exitcode}\\n' --max-time 5 http://broker.kubeclaw-e2e.svc.cluster.local:8443/echo-passthrough/get; curl -s -o /dev/null -w 'EXTERNAL_EXIT=%{exitcode}\\n' --max-time 5 --insecure https://1.1.1.1/; true";

fn probe_job_manifest(name: &str, labelled: bool) -> String {
    let labels_block = if labelled {
        "      labels:\n        kubeclaw.io/workload: \"true\"\n"
    } else {
        ""
    };
    format!(
        r#"apiVersion: batch/v1
kind: Job
metadata:
  name: {name}
  namespace: {ns}
spec:
  backoffLimit: 0
  activeDeadlineSeconds: 60
  ttlSecondsAfterFinished: 300
  template:
    metadata:
{labels_block}    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      dnsPolicy: "None"
      dnsConfig:
        nameservers: ["10.96.0.53"]
      containers:
        - name: probe
          image: curlimages/curl:8.10.1
          command: ["/bin/sh", "-c", "{script}"]
"#,
        name = name,
        ns = NAMESPACE,
        labels_block = labels_block,
        script = PROBE_SCRIPT
    )
}

fn extract_exit_code(logs: &str, key: &str) -> Option<i32> {
    logs.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .and_then(|v| v.trim().parse().ok())
}

// This denial holds for every tool Job NOT bound to an operator egress profile. A bound pod additionally reaches whatever
// the operator's NetworkPolicy allows; that exception, and the unprofiled twin that stays denied, are covered in
// e2e/tests/egress_profiles.rs (docs/specs/2026-10-26-v2-egress-profiles.md P1).
#[test]
fn egress_to_noncatalogued_host_is_denied() -> Result<()> {
    let _ring = keyring(); // brings the broker up if this is the first test to run
    const CONTROL: &str = "probe-control";
    const DENIED: &str = "probe-denied";
    delete_if_exists("job", CONTROL);
    delete_if_exists("job", DENIED);

    // The control pod carries no kubeclaw.io/workload label, so the
    // NetworkPolicy does not select it at all.
    kubectl_apply(&probe_job_manifest(CONTROL, false))?;
    kubectl_apply(&probe_job_manifest(DENIED, true))?;

    let control_outcome = wait_for_job(CONTROL, Duration::from_secs(60))?;
    let control_logs = job_logs(CONTROL)?;
    let control_broker = extract_exit_code(&control_logs, "BROKER_EXIT").ok_or_else(|| {
        anyhow!("HARNESS_BROKEN: control probe produced no BROKER_EXIT line: {control_logs}")
    })?;
    let control_external = extract_exit_code(&control_logs, "EXTERNAL_EXIT").ok_or_else(|| {
        anyhow!("HARNESS_BROKEN: control probe produced no EXTERNAL_EXIT line: {control_logs}")
    })?;

    // If the unrestricted control pod can't reach the open internet either,
    // the cluster/host has no outbound path at all and the negative
    // assertion below would be meaningless - fail loudly instead of
    // reporting a false "denied".
    assert_eq!(control_outcome, JobOutcome::Succeeded);
    assert_eq!(
        control_broker, 0,
        "HARNESS_BROKEN: even the unrestricted control pod couldn't reach the broker: {control_logs}"
    );
    assert_eq!(
        control_external, 0,
        "HARNESS_BROKEN: even the unrestricted control pod couldn't reach 1.1.1.1 - this cluster/host has no outbound path at all, so egress denial cannot be evaluated: {control_logs}"
    );

    let denied_outcome = wait_for_job(DENIED, Duration::from_secs(60))?;
    let denied_logs = job_logs(DENIED)?;
    let denied_broker = extract_exit_code(&denied_logs, "BROKER_EXIT").ok_or_else(|| {
        anyhow!("HARNESS_BROKEN: policy-labelled probe produced no BROKER_EXIT line: {denied_logs}")
    })?;
    let denied_external = extract_exit_code(&denied_logs, "EXTERNAL_EXIT").ok_or_else(|| {
        anyhow!(
            "HARNESS_BROKEN: policy-labelled probe produced no EXTERNAL_EXIT line: {denied_logs}"
        )
    })?;

    assert_eq!(
        denied_outcome, JobOutcome::Succeeded,
        "probe Job itself should exit 0 even though the curl inside it timed out - the script only reports exit codes, it doesn't propagate them"
    );
    assert_eq!(
        denied_broker, 0,
        "HARNESS_BROKEN: the labelled pod couldn't reach the broker either - its network stack or DNS is broken, not just its non-catalogued egress: {denied_logs}"
    );

    // curl exit 28 = operation timeout: the specific signature of Cilium's
    // silent default-deny drop (no RST, no ICMP, just silence). Any other
    // non-zero code - 6 (DNS failure), 7 (connection refused), etc. - is NOT
    // evidence of policy enforcement and must not be reported as a pass.
    assert_eq!(
        denied_external, 28,
        "egress to 1.1.1.1 did not fail the way policy denial should (curl exit 28 = timeout); got exit {denied_external}, which is inconclusive at best and a policy leak at worst: {denied_logs}"
    );
    Ok(())
}

// ---------- assertion 4: expired token is rejected ----------

#[test]
fn expired_token_is_rejected() -> Result<()> {
    let token = mint("tool-expired", "e2e-principal", &["echo-credentialed"], 1)?;
    std::thread::sleep(Duration::from_secs(3));

    create_token_secret("tool-expired-token", &token)?;
    delete_if_exists("job", "tool-expired");

    let manifest = credentialed_job_manifest("tool-expired", "tool-expired-token");
    kubectl_apply(&manifest)?;
    feed_stdin(
        "tool-expired",
        r#"{"tool":"http_get","arguments":{"path":"/headers"},"turn_id":"e2e-expired","workspace":"/workspace"}"#,
    )?;

    // A failed measurement must not look like a valid answer: if the Job
    // never finishes at all, that's a harness problem, not evidence either way.
    let outcome = wait_for_job("tool-expired", Duration::from_secs(60))?;
    assert_ne!(
        outcome,
        JobOutcome::TimedOut,
        "HARNESS_BROKEN: expired-token Job never completed - can't tell whether the broker rejected the token"
    );

    let logs = job_logs("tool-expired")?;
    match parse_result(&logs) {
        Ok(result) => {
            assert!(
                result.is_error,
                "broker accepted an expired token and the tool reported success: {logs}"
            );
            let text = result
                .content
                .first()
                .map(|c| c.text.to_lowercase())
                .unwrap_or_default();
            assert!(
                text.contains("401") || text.contains("403") || text.contains("expired") || text.contains("unauthor"),
                "tool did report an error, but not one that looks like the broker rejecting an expired token: {logs}"
            );
        }
        Err(_) => {
            // Non-JSON stdout / non-zero exit is also an acceptable rejection
            // shape per the tool contract (spec §6.2) - but only if the Job's
            // own status actually recorded a failure, not a success we merely
            // failed to parse.
            assert_eq!(
                outcome,
                JobOutcome::Failed,
                "tool stdout wasn't a CallToolResult, and the Job didn't fail either - can't confirm the token was rejected: {logs}"
            );
        }
    }

    // Positive control, in the same test: mint a *fresh, valid* token for
    // the exact same route and principal, and prove it succeeds. Without
    // this, "expired is rejected" cannot be told apart from "everything is
    // rejected" - e.g. a token-header contract mismatch between the tool
    // and the broker would 401 every request, expired or not, and this
    // test would have passed while proving nothing about expiry
    // specifically. (This is exactly the class of bug the tool's
    // `x-kubeclaw-token` vs `Authorization` header mismatch was: it would
    // have made this assertion pass for the wrong reason.)
    let valid_token = mint("tool-expired", "e2e-principal", &["echo-credentialed"], 60)?;
    create_token_secret("tool-expired-control-token", &valid_token)?;
    delete_if_exists("job", "tool-expired-control");
    let control_manifest =
        credentialed_job_manifest("tool-expired-control", "tool-expired-control-token");
    kubectl_apply(&control_manifest)?;
    feed_stdin(
        "tool-expired-control",
        r#"{"tool":"http_get","arguments":{"path":"/headers"},"turn_id":"e2e-expired-control","workspace":"/workspace"}"#,
    )?;

    let control_outcome = wait_for_job("tool-expired-control", Duration::from_secs(60))?;
    assert_eq!(
        control_outcome,
        JobOutcome::Succeeded,
        "HARNESS_BROKEN: a freshly minted, non-expired token on the same route was also rejected - \
         the expired-token rejection above cannot be attributed to expiry specifically"
    );
    let control_logs = job_logs("tool-expired-control")?;
    let control_result = parse_result(&control_logs).context(
        "HARNESS_BROKEN: the valid-token positive control didn't even produce a parseable result",
    )?;
    assert!(
        !control_result.is_error,
        "HARNESS_BROKEN: a freshly minted, non-expired token on the same route was rejected - \
         the expired-token rejection above cannot be attributed to expiry specifically: {control_logs}"
    );
    Ok(())
}
