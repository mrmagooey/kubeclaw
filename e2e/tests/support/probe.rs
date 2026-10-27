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
}

impl ProbeSpec {
    pub fn curl(labels: &[(&str, &str)], restricted_dns: bool) -> ProbeSpec {
        ProbeSpec {
            labels: labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            image: CURL_IMAGE.to_string(),
            restricted_dns,
            service_account: None,
        }
    }

    fn canonical(&self) -> String {
        let mut labels = self.labels.clone();
        labels.sort();
        format!("{labels:?}|{}|{}|{:?}", self.image, self.restricted_dns, self.service_account)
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
        let sa = self.service_account.as_ref().map(|s| format!("  serviceAccountName: {s}\n")).unwrap_or_default();
        format!(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: {pod_name}\n  namespace: {NAMESPACE}\n  labels:\n{labels}spec:\n  restartPolicy: Never\n  automountServiceAccountToken: false\n{dns}{sa}  terminationGracePeriodSeconds: 0\n  containers:\n    - name: probe\n      image: {image}\n      command: [\"sleep\", \"3600\"]\n",
            image = self.image
        )
    }
}

static PODS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// True exactly once per process: that probe call keeps the Job path as the pod-creation and NetworkPolicy-admission canary.
pub fn first_probe_in_process() -> bool {
    static FIRST: AtomicBool = AtomicBool::new(true);
    FIRST.swap(false, Ordering::SeqCst)
}

extern "C" fn delete_my_probe_pods() {
    let _ = std::panic::catch_unwind(|| {
        let _ = kubectl_cmd()
            .args(["-n", NAMESPACE, "delete", "pod", "-l", &format!("{PROBE_POD_LABEL}={}", std::process::id()), "--wait=false", "--ignore-not-found"])
            .stdin(Stdio::null())
            .output();
    });
}

fn standing_pod(spec: &ProbeSpec) -> Result<String> {
    let mut g = PODS.lock().unwrap_or_else(|p| p.into_inner());
    let map = g.get_or_insert_with(HashMap::new);
    if let Some(name) = map.get(&spec.key()) {
        return Ok(name.clone());
    }
    static ATEXIT: OnceLock<()> = OnceLock::new();
    ATEXIT.get_or_init(|| unsafe {
        libc::atexit(delete_my_probe_pods);
    });
    let name = format!("probe-{}-{}", std::process::id(), spec.key());
    super::kubectl_apply(&spec.pod_manifest(&name, std::process::id())).with_context(|| format!("creating the standing probe pod {name}"))?;
    map.insert(spec.key(), name.clone());
    if let Err(e) = kubectl(&["-n", NAMESPACE, "wait", "--for=condition=Ready", &format!("pod/{name}"), "--timeout=60s"]) {
        bail!("HARNESS_BROKEN: the standing probe pod {name} was not Ready within 60 s: {e:#}");
    }
    Ok(name)
}

/// Host-side bound on one exec, seconds.
const EXEC_BOUND_SECS: u32 = 90;

/// The script as run in the pod: first clears /tmp (plain and dotfiles) so no state leaks from the previous probe through the shared pod
/// (a failed probe must never report the previous probe's output file), then runs `script`.
pub fn wrap_script(script: &str) -> String {
    format!("rm -rf /tmp/* /tmp/.[!.]* 2>/dev/null; {script}")
}

/// The one place canary-or-exec is decided: the first probe in a process runs `job` (the real Job path, which proves pod creation and
/// NetworkPolicy admission); every later one runs in the standing pod. Same return contract either way.
pub fn probe(spec: &ProbeSpec, script: &str, env: &[(&str, &str)], job: impl FnOnce() -> Result<String>) -> Result<String> {
    if first_probe_in_process() {
        job()
    } else {
        probe_exec(spec, script, env)
    }
}

/// Runs `script` with `sh -c` in the standing pod for `spec` and returns its stdout followed by its stderr (a Job's log carries both).
/// `env` are `KEY=VALUE` words prefixed with `env` (throwaway e2e tokens travel here instead of a Secret-backed env).
pub fn probe_exec(spec: &ProbeSpec, script: &str, env: &[(&str, &str)]) -> Result<String> {
    let pod = standing_pod(spec)?;
    let inner = kubectl_cmd();
    // Host-side bound: `timeout` kills a hung exec (an unresponsive node / API server) instead of hanging the test process.
    let mut cmd = std::process::Command::new("timeout");
    cmd.arg(EXEC_BOUND_SECS.to_string()).arg(inner.get_program()).args(inner.get_args());
    cmd.args(["-n", NAMESPACE, "exec", &pod, "--", "env"]);
    for (k, v) in env {
        cmd.arg(format!("{k}={v}"));
    }
    cmd.args(["sh", "-c", &wrap_script(script)]).stdin(Stdio::null());
    let out = cmd.output().with_context(|| format!("exec into {pod}"))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if !out.status.success() && text.trim().is_empty() {
        bail!("kubectl exec into the standing probe pod {pod} failed ({}) with no output", out.status);
    }
    Ok(text)
}

/// Deletes every standing probe pod, whatever process created it. Called once per process from `with_housekeeping` (the sweep step).
pub fn sweep_standing_probe_pods() {
    let _ = kubectl_cmd()
        .args(["-n", NAMESPACE, "delete", "pod", "-l", PROBE_POD_LABEL, "--wait=false", "--ignore-not-found"])
        .stdin(Stdio::null())
        .output();
}
