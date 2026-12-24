//! Network probes through a standing pod instead of a Job per probe (docs/specs/2026-10-27-v2-test-speed.md D14). One pod per distinct
//! (labels, dnsPolicy, serviceAccount, image) is created on first use with the SAME labels, DNS and service account the Job pod had, so
//! the same NetworkPolicy applies; probes are `kubectl exec ... sh -c <script>`. Not Ready in 60 s is an error naming the pod, never a
//! silent fallback. Pods are deleted at process exit; a killed process's leftovers are swept by label at the next init.
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::{bail, Context, Result};

use super::{kubectl, kubectl_cmd, NAMESPACE};

pub const PROBE_POD_LABEL: &str = "kubeclaw.io/e2e-probe-pod";
const CURL_IMAGE: &str = "curlimages/curl:8.10.1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeSpec {
    pub labels: Vec<(String, String)>,
    pub image: String,
    /// `dnsPolicy: None` with nameserver 10.96.0.53 (the restricted-DNS Service the tool Jobs use)
    pub restricted_dns: bool,
    pub service_account: Option<String>,
    /// Read-only Secret volumes as (secret name, mount path), as a Job pod mounting a CA bundle would have.
    pub secret_mounts: Vec<(String, String)>,
}

impl ProbeSpec {
    pub fn curl(labels: &[(&str, &str)], restricted_dns: bool) -> ProbeSpec {
        ProbeSpec {
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            image: CURL_IMAGE.to_string(),
            restricted_dns,
            service_account: None,
            secret_mounts: Vec::new(),
        }
    }

    pub fn with_secret_mount(mut self, secret: &str, path: &str) -> ProbeSpec {
        self.secret_mounts
            .push((secret.to_string(), path.to_string()));
        self
    }

    fn canonical(&self) -> String {
        let mut labels = self.labels.clone();
        labels.sort();
        let mut mounts = self.secret_mounts.clone();
        mounts.sort();
        let mounts = if mounts.is_empty() {
            String::new()
        } else {
            format!("|{mounts:?}")
        };
        format!(
            "{labels:?}|{}|{}|{:?}{mounts}",
            self.image, self.restricted_dns, self.service_account
        )
    }

    /// `p` + 16 hex digits of FNV-1a over the canonical form: stable across runs (unlike `DefaultHasher`) and DNS-label safe.
    pub fn key(&self) -> String {
        let mut h: u64 = 0xcbf29ce484222325;
        for b in self.canonical().bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
        format!("p{h:016x}")
    }

    pub fn pod_manifest(&self, pod_name: &str, owner_pid: u32) -> String {
        let mut labels = String::new();
        for (k, v) in &self.labels {
            labels.push_str(&format!("    {k}: \"{v}\"\n"));
        }
        labels.push_str(&format!("    {PROBE_POD_LABEL}: \"{owner_pid}\"\n"));
        let dns = if self.restricted_dns {
            "  dnsPolicy: \"None\"\n  dnsConfig:\n    nameservers: [\"10.96.0.53\"]\n"
        } else {
            ""
        };
        let sa = self
            .service_account
            .as_ref()
            .map(|s| format!("  serviceAccountName: {s}\n"))
            .unwrap_or_default();
        let (mut volumes, mut mounts) = (String::new(), String::new());
        for (i, (secret, path)) in self.secret_mounts.iter().enumerate() {
            if i == 0 {
                volumes.push_str("  volumes:\n");
                mounts.push_str("      volumeMounts:\n");
            }
            volumes.push_str(&format!(
                "    - name: s{i}\n      secret:\n        secretName: {secret}\n"
            ));
            mounts.push_str(&format!(
                "        - name: s{i}\n          mountPath: {path}\n          readOnly: true\n"
            ));
        }
        format!(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: {pod_name}\n  namespace: {NAMESPACE}\n  labels:\n{labels}spec:\n  restartPolicy: Never\n  automountServiceAccountToken: false\n{dns}{sa}{volumes}  terminationGracePeriodSeconds: 0\n  containers:\n    - name: probe\n      image: {image}\n      command: [\"sleep\", \"2147483647\"]\n{mounts}",
            image = self.image
        )
    }
}

/// Per spec key: the cached pod name (None until created, or after it was discarded). The slot's mutex is also the per-spec EXEC mutex, so
/// same-spec probes from parallel test threads run one at a time and cannot wipe each other's /tmp. The global map lock is held only to
/// fetch the slot, so a slow pod for one spec never blocks another spec.
type Slot = std::sync::Arc<Mutex<Option<String>>>;
static PODS: Mutex<Option<HashMap<String, Slot>>> = Mutex::new(None);
static POD_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn slot_for(spec: &ProbeSpec) -> Slot {
    let mut g = PODS.lock().unwrap_or_else(|p| p.into_inner());
    g.get_or_insert_with(HashMap::new)
        .entry(spec.key())
        .or_default()
        .clone()
}

/// True exactly once per process: that probe call keeps the Job path as the pod-creation and NetworkPolicy-admission canary.
pub fn first_probe_in_process() -> bool {
    static FIRST: AtomicBool = AtomicBool::new(true);
    FIRST.swap(false, Ordering::SeqCst)
}

extern "C" fn delete_my_probe_pods() {
    let _ = std::panic::catch_unwind(|| {
        let _ = kubectl_cmd()
            .args([
                "-n",
                NAMESPACE,
                "delete",
                "pod",
                "-l",
                &format!("{PROBE_POD_LABEL}={}", std::process::id()),
                "--wait=false",
                "--ignore-not-found",
            ])
            .stdin(Stdio::null())
            .output();
    });
}

fn delete_pod(name: &str) {
    let _ = kubectl_cmd()
        .args([
            "-n",
            NAMESPACE,
            "delete",
            "pod",
            name,
            "--wait=false",
            "--ignore-not-found",
        ])
        .stdin(Stdio::null())
        .output();
}

/// Creates the pod and waits for Ready. The name is returned (and so cached by the caller) only after Ready succeeded; on any failure the
/// pod is deleted and the error returned, so a later probe starts over instead of exec-ing into an unusable pod.
fn create_pod(spec: &ProbeSpec) -> Result<String> {
    static ATEXIT: OnceLock<()> = OnceLock::new();
    ATEXIT.get_or_init(|| unsafe {
        libc::atexit(delete_my_probe_pods);
    });
    let name = format!(
        "probe-{}-{}-{}",
        std::process::id(),
        spec.key(),
        POD_SEQ.fetch_add(1, Ordering::SeqCst)
    );
    super::kubectl_apply(&spec.pod_manifest(&name, std::process::id()))
        .with_context(|| format!("creating the standing probe pod {name}"))?;
    if let Err(e) = kubectl(&[
        "-n",
        NAMESPACE,
        "wait",
        "--for=condition=Ready",
        &format!("pod/{name}"),
        "--timeout=60s",
    ]) {
        delete_pod(&name);
        bail!("HARNESS_BROKEN: the standing probe pod {name} was not Ready within 60 s: {e:#}");
    }
    Ok(name)
}

/// Host-side bound on one exec, seconds.
const EXEC_BOUND_SECS: u32 = 90;
/// Last line the wrapped script prints; its absence means the script never ran to its end (exec/transport failure, kill, early `exit`).
pub const DONE_SENTINEL: &str = "__KUBECLAW_PROBE_DONE__";

/// Escapes a raw shell script for embedding in a YAML double-quoted scalar (`command: [..., "<here>"]`), so a Job manifest and the
/// standing-pod exec path share ONE raw script definition and the Job's `sh -c` receives exactly the raw text.
pub fn yaml_dq(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

/// The caller's script in a subshell, then [`DONE_SENTINEL`]: an `exit N` in the script ends only the subshell, so the sentinel is always
/// reached and the script's own status travels through its output. The newline before `)` keeps a trailing `# comment` from eating it.
pub fn contain_script(script: &str) -> String {
    format!("(\n{script}\n)\necho {DONE_SENTINEL}")
}

/// The script as run in the pod: first clears /tmp (plain and dotfiles) so no state leaks from the previous probe through the shared pod
/// (a failed probe must never report the previous probe's output file), then [`contain_script`].
pub fn wrap_script(script: &str) -> String {
    format!(
        "rm -rf /tmp/* /tmp/.[!.]* 2>/dev/null; {}",
        contain_script(script)
    )
}

/// The argv tail after the kubectl program and its context flags: `-n NS exec POD -- env K=V... sh -c <wrapped>`.
pub fn exec_tail(pod: &str, env: &[(&str, &str)], script: &str) -> Vec<String> {
    let mut v: Vec<String> = ["-n", NAMESPACE, "exec", pod, "--", "env"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    v.extend(env.iter().map(|(k, val)| format!("{k}={val}")));
    v.extend(["sh".to_string(), "-c".to_string(), wrap_script(script)]);
    v
}

/// `timeout <bound> <context-pinned kubectl> <exec_tail>`: the host-side bound kills a hung exec instead of hanging the test process.
pub fn exec_command(
    pod: &str,
    env: &[(&str, &str)],
    script: &str,
    bound_secs: u32,
) -> std::process::Command {
    let inner = kubectl_cmd();
    let mut cmd = std::process::Command::new("timeout");
    cmd.arg(bound_secs.to_string())
        .arg(inner.get_program())
        .args(inner.get_args())
        .args(exec_tail(pod, env, script))
        .stdin(Stdio::null());
    cmd
}

/// Turns an exec's raw result into the probe text. Err (never Ok) when the exec itself failed: exit 124 (`timeout` killed it) or no
/// [`DONE_SENTINEL`] in stdout. A script that ended non-zero but reached the sentinel is Ok: its status travels through its own output.
/// The sentinel line is stripped. stderr is appended AFTER stdout, not interleaved as in a Job log, so a script whose parser takes everything
/// after a marker (`BODY=`) depends on its commands (`curl -s`, `head`) being silent on stderr.
pub fn parse_exec_output(stdout: &str, stderr: &str, exit_code: Option<i32>) -> Result<String> {
    if exit_code == Some(124) {
        bail!("probe exec timed out and was killed (exit 124); partial output: {stdout}{stderr}");
    }
    let Some(pos) = stdout.rfind(DONE_SENTINEL) else {
        bail!("probe exec did not reach its done sentinel (exit {exit_code:?}): transport or pod failure, not a script result; output: {stdout}{stderr}");
    };
    let after = &stdout[pos + DONE_SENTINEL.len()..];
    Ok(format!(
        "{}{}{stderr}",
        &stdout[..pos],
        after.strip_prefix('\n').unwrap_or(after)
    ))
}

/// The one place canary-or-exec is decided: the first `probe()` call in the process (whatever its spec) runs `job` (the real Job path,
/// which proves pod creation and NetworkPolicy admission for that spec only); every later one runs in the standing pod. The canary is
/// consumed even if `job` fails. Same return contract either way.
pub fn probe(
    spec: &ProbeSpec,
    script: &str,
    env: &[(&str, &str)],
    job: impl FnOnce() -> Result<String>,
) -> Result<String> {
    if first_probe_in_process() {
        job()
    } else {
        probe_exec(spec, script, env)
    }
}

/// Runs `script` with `sh -c` in the standing pod for `spec` and returns its stdout followed by its stderr (a Job's log carries both),
/// minus the done sentinel. Same-spec calls are serialized. A timeout or transport failure returns Err and discards the pod, so the next
/// probe gets a fresh one. `env` are `KEY=VALUE` words prefixed with `env`.
pub fn probe_exec(spec: &ProbeSpec, script: &str, env: &[(&str, &str)]) -> Result<String> {
    probe_exec_bounded(spec, script, env, EXEC_BOUND_SECS)
}

pub fn probe_exec_bounded(
    spec: &ProbeSpec,
    script: &str,
    env: &[(&str, &str)],
    bound_secs: u32,
) -> Result<String> {
    let slot = slot_for(spec);
    let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
    if guard.is_none() {
        *guard = Some(create_pod(spec)?);
    }
    let pod = guard.clone().expect("just set");
    let result = exec_command(&pod, env, script, bound_secs)
        .output()
        .with_context(|| format!("spawning the exec into {pod}"))
        .and_then(|out| {
            parse_exec_output(
                &String::from_utf8_lossy(&out.stdout),
                &String::from_utf8_lossy(&out.stderr),
                out.status.code(),
            )
        });
    if result.is_err() {
        // Discard: a killed client can leave the in-pod sh running, and a broken pod must not serve the next probe.
        delete_pod(&pod);
        *guard = None;
    }
    result.with_context(|| format!("probe in standing pod {pod}"))
}

/// Deletes every standing probe pod, whatever process created it. Called once per process from `with_housekeeping` (the sweep step).
pub fn sweep_standing_probe_pods() {
    match kubectl_cmd()
        .args([
            "-n",
            NAMESPACE,
            "delete",
            "pod",
            "-l",
            PROBE_POD_LABEL,
            "--wait=false",
            "--ignore-not-found",
        ])
        .stdin(Stdio::null())
        .output()
    {
        Ok(o) if o.status.success() => {}
        Ok(o) => eprintln!(
            "probe-pod sweep: delete failed ({}): {}",
            o.status,
            String::from_utf8_lossy(&o.stderr)
        ),
        Err(e) => eprintln!("probe-pod sweep: could not run: {e}"),
    }
}
