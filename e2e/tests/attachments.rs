// e2e/tests/attachments.rs
//
// Attachments e2e (docs/specs/2026-09-27-v2-attachments.md §6):
// - channel-http posts a small PNG with text; fake-llm echoes proof it
//   received an image block (proto -> blob upload -> store -> turn
//   threading -> LLM image block).
// - An audio attachment with capability-echo registered for
//   kubeclaw/on_attachment; the reply reflects the echoed hook content
//   spliced into context (A9), and the same audio with NO capability
//   registered is refused with A10's fixed wire text -- the positive
//   control that makes the negative mean something.
// - T1 can reach coordinator:9001 (positive control); a T3-labelled probe
//   pod (the same kubeclaw.io/tier the coordinator stamps on every tool
//   Job, crates/coordinator/src/jobs/k8s.rs) cannot.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with
// e2e/manifests/capability-echo.yaml applied, and must run with
// `--test-threads=1` (same reasoning as every other e2e suite's header:
// this suite's setup assumes serial execution against one shared cluster).
mod support;

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use kubeclaw_broker::KeyRing;

use support::*;

const NAMESPACE: &str = "kubeclaw-e2e";

/// The fully-qualified in-cluster endpoint the coordinator dials -- a bare
/// short name would not resolve: like broker.yaml/coordinator.yaml,
/// e2e/manifests/capability-echo.yaml runs with `dnsPolicy: "None"` and no
/// search domains, only a pinned nameserver (see tests/capability.rs's own
/// `CAPABILITY_ENDPOINT`, which this mirrors).
const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        bring_up_broker_and_coordinator()
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

/// Waits for `deployment/capability-echo` to report Ready -- same helper
/// tests/capability.rs uses, duplicated here rather than shared (this
/// codebase's established convention: see egress.rs/range_egress.rs/
/// tunnel.rs, each of which owns its own local copies of these small
/// per-file probe helpers instead of growing support::).
fn wait_for_capability_echo() -> Result<()> {
    let outcome = wait_for_deployment("capability-echo", Duration::from_secs(90));
    if outcome != RolloutOutcome::Ready {
        bail!(
            "HARNESS_BROKEN: deployment/capability-echo never became Ready -- is \
             e2e/manifests/capability-echo.yaml applied, and its image built \
             (`docker build -t capability-echo:e2e ...`)?"
        );
    }
    Ok(())
}

fn write_credential_file(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-attachments-credential-{name}-{}",
        std::process::id()
    ));
    let mut f = std::fs::File::create(&path).expect("failed to create credential temp file");
    f.write_all(credential.as_bytes())
        .expect("write credential");
    path
}

/// A minimal valid PNG (1x1, from the PNG signature + IHDR/IDAT/IEND for a
/// 1x1 white pixel) -- small enough to be a trivially fast upload, still
/// real enough that image sniffing (if this milestone's mime check ever
/// grows one) would accept it. The mime allow-list in this milestone
/// trusts the channel-declared Content-Type, so any non-empty byte string
/// would pass -- this is real PNG bytes anyway, since a future reader of
/// this test file should not have to wonder.
const ONE_PIXEL_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

const AUDIO_BYTES: &[u8] = b"pretend-this-is-a-wav-file-1234"; // 32 bytes

// ---------- test 1: image turn, positive ----------

#[test]
fn channel_http_posts_a_png_and_fake_llm_confirms_it_saw_an_image() -> Result<()> {
    let _ring = broker_and_coordinator();
    let credential = seed_e2e_fixture("attach-img", "img-user", &[], &[])?;
    let credential_file = write_credential_file("img", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    // A12: ChannelHttpProcess::start already opens and holds its own
    // port-forward to coordinator:9001 (blob upload) for the life of the
    // process -- no separate blob port-forward or KUBECLAW_BLOB_BASE_URL
    // override needed here.
    let adapter =
        ChannelHttpProcess::start(&binary, &coordinator_addr, "attach-img", &credential_file)?;

    let data_b64 = base64::engine::general_purpose::STANDARD.encode(ONE_PIXEL_PNG);
    let client = reqwest::blocking::Client::new();
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-img",
            "text": "what is this",
            "idempotency_key": "attach-img-1",
            "attachments": [{"mime": "image/png", "data_base64": data_b64}],
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message failed")?;
    assert!(
        resp.status().is_success(),
        "channel-http returned {}",
        resp.status()
    );
    let body = resp.text()?;
    let events = parse_sse_events(&body);
    let done = events
        .iter()
        .find(|e| e["done"] == true)
        .ok_or_else(|| anyhow!("HARNESS_BROKEN: no done event in SSE stream: {body}"))?;
    let text = done["text"].as_str().unwrap_or_default();
    assert!(
        text.contains(&format!("saw image image/png {}", ONE_PIXEL_PNG.len())),
        "expected fake-llm's image-receipt proof in the reply, got: {text}"
    );
    Ok(())
}

// ---------- test 2: audio via on_attachment, positive ----------

#[test]
fn an_audio_attachment_is_echoed_by_capability_echos_on_attachment_hook() -> Result<()> {
    let _ring = broker_and_coordinator();
    wait_for_capability_echo()?;

    let credential = seed_e2e_fixture_with_capability(
        "attach-audio",
        "audio-user",
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &["kubeclaw/on_attachment"])],
    )?;
    let credential_file = write_credential_file("audio", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter =
        ChannelHttpProcess::start(&binary, &coordinator_addr, "attach-audio", &credential_file)?;

    let data_b64 = base64::engine::general_purpose::STANDARD.encode(AUDIO_BYTES);
    let client = reqwest::blocking::Client::new();
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-audio",
            "text": "transcribe this",
            "idempotency_key": "attach-audio-1",
            "attachments": [{"mime": "audio/wav", "data_base64": data_b64}],
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message failed")?;
    assert!(
        resp.status().is_success(),
        "channel-http returned {}",
        resp.status()
    );
    let body = resp.text()?;
    let events = parse_sse_events(&body);
    let done = events
        .iter()
        .find(|e| e["done"] == true)
        .ok_or_else(|| anyhow!("HARNESS_BROKEN: no done event in SSE stream: {body}"))?;
    let text = done["text"].as_str().unwrap_or_default();
    assert!(
        text.contains(&format!("echo attachment audio/wav {}", AUDIO_BYTES.len())),
        "expected capability-echo's on_attachment proof spliced into the reply, got: {text}"
    );
    Ok(())
}

// ---------- test 3: audio with no on_attachment capability, negative (A10) ----------

/// Positive control for the refusal below lives in test 2 above: the same
/// audio mime, same byte shape, WITH a capability registered succeeds and
/// carries real echoed content. Here, no capability offers
/// `kubeclaw/on_attachment` at all, so `run_turn_body` (A10,
/// crates/coordinator/src/turn/mod.rs) must fail closed with its fixed,
/// wire-safe `AudioTranscriptionUnavailable` text -- asserted verbatim, not
/// merely "not the echoed text", so a harness bug that returns some other
/// unrelated error can't pass this silently.
#[test]
fn an_audio_attachment_without_on_attachment_capability_is_refused() -> Result<()> {
    let _ring = broker_and_coordinator();
    let credential = seed_e2e_fixture("attach-audio-neg", "audio-neg-user", &[], &[])?;
    let credential_file = write_credential_file("audio-neg", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        "attach-audio-neg",
        &credential_file,
    )?;

    let data_b64 = base64::engine::general_purpose::STANDARD.encode(AUDIO_BYTES);
    let client = reqwest::blocking::Client::new();
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-audio-neg",
            "text": "transcribe this",
            "idempotency_key": "attach-audio-neg-1",
            "attachments": [{"mime": "audio/wav", "data_base64": data_b64}],
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message failed")?;
    assert!(
        resp.status().is_success(),
        "channel-http returned {}",
        resp.status()
    );
    let body = resp.text()?;
    let events = parse_sse_events(&body);
    let done = events
        .iter()
        .find(|e| e["done"] == true)
        .ok_or_else(|| anyhow!("HARNESS_BROKEN: no done event in SSE stream: {body}"))?;
    let text = done["text"].as_str().unwrap_or_default();
    // channel-http renders a turn error as its Debug form,
    // `Error { code: "turn_error", message: "<wire text>" }` (the same
    // rendering quota_admin.rs matches against) -- so assert the exact A10
    // wire text as the quoted message, and that it came as a turn_error.
    assert!(
        text.contains(
            r#"message: "audio attachments need a transcription capability; none is enabled""#
        ) && text.contains(r#"code: "turn_error""#),
        "A10's exact wire text must reach the channel as a turn_error when no \
         on_attachment capability is registered, got: {text}"
    );
    Ok(())
}

// ---------- test 4: T1/T3 blob-port NetworkPolicy probe ----------

fn delete_if_exists(kind: &str, name: &str) {
    let _ = Command::new("kubectl")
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

fn kubectl_apply(yaml: &str) -> Result<()> {
    let mut child = Command::new("kubectl")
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

const BLOB_PROBE_SCRIPT: &str = "set -x; curl -s -o /dev/null -w 'BLOB_EXIT=%{exitcode}\\n' --max-time 5 http://coordinator.kubeclaw-e2e.svc.cluster.local:9001/v1/blobs; true";

/// `tier` is the exact `kubeclaw.io/tier` value the coordinator's own
/// T1/T3 NetworkPolicy clauses gate on -- `"t1"` (allowed to reach :9001,
/// e2e/manifests/networkpolicy.yaml's `kubeclaw-workload-t1-egress`) or
/// `"t3"` (the tag `build_job_spec`, crates/coordinator/src/jobs/k8s.rs,
/// stamps on every tool Job pod, which that policy does not select).
/// Labelling a synthetic probe pod this way tests exactly what a real pod
/// of that tier gets, since the policy selects by label alone.
fn probe_job_manifest(name: &str, tier: &str) -> String {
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
      labels:
        kubeclaw.io/workload: "true"
        kubeclaw.io/tier: "{tier}"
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
"#,
        name = name,
        ns = NAMESPACE,
        tier = tier,
        script = BLOB_PROBE_SCRIPT,
    )
}

fn extract_exit_code(logs: &str, key: &str) -> Option<i32> {
    logs.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .and_then(|v| v.trim().parse().ok())
}

#[test]
fn t1_can_reach_coordinator_blob_port_t3_cannot() -> Result<()> {
    let _ring = broker_and_coordinator();
    const T1: &str = "attach-probe-t1";
    const T3: &str = "attach-probe-t3";
    delete_if_exists("job", T1);
    delete_if_exists("job", T3);

    kubectl_apply(&probe_job_manifest(T1, "t1"))?;
    kubectl_apply(&probe_job_manifest(T3, "t3"))?;

    let t1_outcome = wait_for_job(T1, Duration::from_secs(60))?;
    let t1_logs = job_logs(T1)?;
    let t1_exit = extract_exit_code(&t1_logs, "BLOB_EXIT")
        .ok_or_else(|| anyhow!("HARNESS_BROKEN: T1 probe produced no BLOB_EXIT line: {t1_logs}"))?;
    assert_eq!(
        t1_outcome,
        JobOutcome::Succeeded,
        "the T1 probe Job itself must run to completion: {t1_logs}"
    );
    assert_eq!(
        t1_exit, 0,
        "HARNESS_BROKEN: even a T1-labelled pod couldn't reach coordinator:9001 at all: {t1_logs}"
    );

    let t3_outcome = wait_for_job(T3, Duration::from_secs(60))?;
    let t3_logs = job_logs(T3)?;
    let t3_exit = extract_exit_code(&t3_logs, "BLOB_EXIT")
        .ok_or_else(|| anyhow!("HARNESS_BROKEN: T3 probe produced no BLOB_EXIT line: {t3_logs}"))?;
    assert_eq!(
        t3_outcome,
        JobOutcome::Succeeded,
        "the probe Job itself should exit 0 even though curl timed out inside it: {t3_logs}"
    );
    assert_ne!(
        t3_exit, 0,
        "a T3-labelled pod must NOT be able to reach coordinator:9001 (curl exit 0 means it connected): {t3_logs}"
    );
    Ok(())
}
