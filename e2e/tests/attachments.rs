// e2e/tests/attachments.rs
//
// Attachments e2e (docs/specs/2026-09-27-v2-attachments.md §6):
// - channel-http posts a small PNG with text; fake-llm echoes proof it
//   received an image block (proto -> blob upload -> store -> turn
//   threading -> LLM image block).
// - An audio attachment with capability-echo registered for
//   kubeclaw/on_attachment; the reply reflects the echoed hook content
//   spliced into context (A9) and the speech-to-text fallback makes no
//   request for it; the same audio with NO capability registered goes to
//   the fallback (docs/specs/2026-12-03-v2-voice.md; the e2e coordinator
//   sets KUBECLAW_STT_UPSTREAM), and when that transcription fails the turn
//   is refused with the fixed "audio transcription failed" text -- the
//   positive control that makes the negative mean something. (A10's old
//   "none is enabled" text, for an install with no STT, is pinned in
//   crates/coordinator/tests/voice_turn.rs.)
// - T1 can reach coordinator:9001 (positive control); a T3-labelled probe
//   pod (the same kubeclaw.io/tier the coordinator stamps on every tool
//   Job, crates/coordinator/src/jobs/k8s/) cannot.
// - Tool workspace attachments (docs/specs/2026-09-30-v2-tool-attachments.md):
//   a needs_workspace tool receives the current message's image under
//   /workspace with the exact sha256; no attachment -> empty manifest; a
//   tool without needs_workspace sees nothing; and a broken workspace-init
//   image fails only that tool call while the turn completes (R-TA5).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with
// e2e/manifests/capability-echo.yaml applied, and must run with
// `--test-threads=1` (same reasoning as every other e2e suite's header:
// this suite's setup assumes serial execution against one shared cluster).
mod support;

use support::kubectl_cmd;

use std::io::Write;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use kubeclaw_broker::KeyRing;
use sha2::{Digest, Sha256};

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
        adopt_or_bring_up().map(|(ring, _)| ring)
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

/// Hex sha256 of `bytes` -- used to assert the reference
/// `tool-workspace-read` tool's reply names the EXACT same digest the test
/// itself computed of the bytes it sent, proving real bytes reached a file
/// the tool actually read (not merely that a file of the right size
/// existed).
fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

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

/// #74: the adapter forwards the attachment's `mime` verbatim as the upload
/// `Content-Type`; a parameterised, mixed-case type must be accepted and
/// stored normalised, so the model still sees a plain `image/png`.
#[test]
fn a_parameterised_content_type_upload_is_accepted_and_seen_as_plain_image_png() -> Result<()> {
    let _ring = broker_and_coordinator();
    let credential = seed_e2e_fixture("attach-param", "param-user", &[], &[])?;
    let credential_file = write_credential_file("param", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter =
        ChannelHttpProcess::start(&binary, &coordinator_addr, "attach-param", &credential_file)?;

    let text = post_message_and_read_reply(
        &adapter.http_addr,
        "conv-param",
        "attach-param-1",
        "what is this",
        Some(("IMAGE/PNG; charset=binary", ONE_PIXEL_PNG)),
    )?;
    assert!(
        text.contains(&format!("saw image image/png {}", ONE_PIXEL_PNG.len())),
        "expected the normalised image/png receipt in the reply, got: {text}"
    );
    Ok(())
}

/// Spec 4.4: a PDF with no on_attachment hook covering it used to be refused; it is now sent to the provider as a native
/// `document` block, which fake-llm reports as `saw document <media_type> <decoded length>`. No capability is seeded, so no
/// hook can cover the document.
#[test]
fn a_pdf_with_no_document_hook_reaches_the_model_natively_and_fake_llm_confirms_it() -> Result<()> {
    const PDF_BYTES: &[u8] = b"%PDF-1.7 pretend report body";
    let _ring = broker_and_coordinator();
    let credential = seed_e2e_fixture("attach-doc", "doc-user", &[], &[])?;
    let credential_file = write_credential_file("doc", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter =
        ChannelHttpProcess::start(&binary, &coordinator_addr, "attach-doc", &credential_file)?;

    let data_b64 = base64::engine::general_purpose::STANDARD.encode(PDF_BYTES);
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-doc",
            "text": "summarise this",
            "idempotency_key": "attach-doc-1",
            "attachments": [{"mime": "application/pdf", "data_base64": data_b64, "name": "report.pdf"}],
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
        text.contains(&format!("saw document application/pdf {}", PDF_BYTES.len())),
        "expected fake-llm's document-receipt proof in the reply (the PDF reached the provider natively), got: {text}"
    );
    Ok(())
}

/// How many transcription requests fake-llm has recorded so far (its `/debug/calls`); callers compare a before and an after.
fn transcription_calls() -> Result<usize> {
    let pf = PortForward::start("fake-llm", 8080)?;
    Ok(fake_llm_call_list(pf.local_port)?
        .iter()
        .filter(|c| c["path"] == "/v1/audio/transcriptions")
        .count())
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
    let stt_before = transcription_calls()?;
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
    assert_eq!(
        transcription_calls()? - stt_before,
        0,
        "a capability covered the audio: the speech-to-text fallback must make no request"
    );
    Ok(())
}

// ---------- test 3: audio with no on_attachment capability and a failing transcription, negative ----------

/// Positive control for the refusal below lives in test 2 above: the same
/// audio mime WITH a capability registered succeeds and carries real echoed
/// content. Here, no capability offers `kubeclaw/on_attachment`, so the
/// speech-to-text fallback takes the audio (the e2e coordinator sets
/// KUBECLAW_STT_UPSTREAM) and fake-llm answers 500 for audio bytes that
/// contain `FAIL_STT`: the turn must fail closed with the fixed, wire-safe
/// `AudioTranscriptionFailed` text -- asserted verbatim, not merely "not the
/// echoed text", so a harness bug that returns some other unrelated error
/// can't pass this silently. The old "none is enabled" text (an install
/// without STT) is pinned in crates/coordinator/tests/voice_turn.rs.
#[test]
fn an_audio_attachment_whose_transcription_fails_is_refused() -> Result<()> {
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

    let data_b64 = base64::engine::general_purpose::STANDARD.encode(b"FAIL_STT pretend wav");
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
    // rendering quota_admin.rs matches against) -- so assert the exact
    // wire text as the quoted message, and that it came as a turn_error.
    assert!(
        text.contains(r#"message: "audio transcription failed""#)
            && text.contains(r#"code: "turn_error""#),
        "the fixed transcription-failure text must reach the channel as a turn_error when no \
         on_attachment capability is registered and the fallback fails, got: {text}"
    );
    Ok(())
}

// ---------- test 4: T1/T3 blob-port NetworkPolicy probe ----------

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

const BLOB_PROBE_SCRIPT: &str = "set -x; curl -s -o /dev/null -w 'BLOB_EXIT=%{exitcode}\\n' --max-time 5 http://coordinator.kubeclaw-e2e.svc.cluster.local:9001/v1/blobs; true";

/// `tier` is the exact `kubeclaw.io/tier` value the coordinator's own
/// T1/T3 NetworkPolicy clauses gate on -- `"t1"` (allowed to reach :9001,
/// e2e/manifests/networkpolicy.yaml's `kubeclaw-workload-t1-egress`) or
/// `"t3"` (the tag `build_job_spec`, crates/coordinator/src/jobs/k8s/,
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

// ---------- test 5: workspace-read tool sees the turn's attachment ----------

const WORKSPACE_TOOL_IMAGE: &str = "tool-workspace-read:e2e";

/// Registered `needs_workspace: true` in every test that uses it (tests
/// 5, 7, 8 below).
const WORKSPACE_TOOL_NAME: &str = "tool_workspace_read";

/// A DISTINCT tool name from `WORKSPACE_TOOL_NAME`, same image, registered
/// `needs_workspace: false` -- fix round 1, finding 3: `broker_and_
/// coordinator()`'s `OnceLock` shares one Postgres/coordinator across
/// every test in this binary (`--test-threads=1`), so two tests that need
/// the SAME tool name to carry two DIFFERENT `needs_workspace` values
/// would otherwise race libtest's own (alphabetical) run order against
/// whichever seed call happened to run first. A distinct name sidesteps
/// that entirely; `run_seed_e2e_fixture`'s own `needs_workspace` upsert
/// (kubeclaw-coordinator.rs fix round 1) is the second, independent half
/// of this fix, for defense in depth.
const PLAIN_TOOL_NAME: &str = "tool_workspace_read_plain";

/// A `CALL_TOOL:<tool>:{}` directive for `tool`, taking no arguments --
/// fix round 1, findings 1-2: fake-llm's `decide_reply`
/// (reference/fake-llm/src/lib.rs) only emits a real `tool_use` for an
/// explicit directive matching this exact shape; plain English text (what
/// every one of these four tests originally sent) never reaches the
/// CALL_TOOL scan at all. R-TA7 (same fix round) additionally reordered
/// `decide_reply` so this directive wins over the image-echo branch even
/// when the SAME message also carries an image attachment (every one of
/// these tests except test 7 does) -- see that reorder's own doc comment
/// in reference/fake-llm/src/lib.rs for why.
fn call_tool_directive(tool: &str) -> String {
    format!("CALL_TOOL:{tool}:{{}}")
}

/// Posts a message with `text` and, if `attachment` is `Some`, one
/// attachment of that mime/bytes -- the same POST/SSE-read shape test 1
/// above uses, shared here since tests 5-8 all need exactly this and
/// nothing else about them differs.
fn post_message_and_read_reply(
    http_addr: &str,
    conversation: &str,
    idempotency_key: &str,
    text: &str,
    attachment: Option<(&str, &[u8])>,
) -> Result<String> {
    let mut body = serde_json::json!({
        "user": "e2e-user",
        "conversation": conversation,
        "text": text,
        "idempotency_key": idempotency_key,
    });
    if let Some((mime, bytes)) = attachment {
        let data_b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        body["attachments"] = serde_json::json!([{"mime": mime, "data_base64": data_b64}]);
    }
    let client = reqwest::blocking::Client::new();
    let resp = client
        .post(format!("http://{http_addr}/message"))
        .json(&body)
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message failed")?;
    assert!(
        resp.status().is_success(),
        "channel-http returned {}",
        resp.status()
    );
    let response_body = resp.text()?;
    let events = parse_sse_events(&response_body);
    let done = events
        .iter()
        .find(|e| e["done"] == true)
        .ok_or_else(|| anyhow!("HARNESS_BROKEN: no done event in SSE stream: {response_body}"))?;
    Ok(done["text"].as_str().unwrap_or_default().to_string())
}

#[test]
fn channel_http_posts_a_png_and_the_workspace_tool_reports_its_sha256() -> Result<()> {
    let _ring = broker_and_coordinator();
    let credential = seed_e2e_fixture_with_workspace_tool(
        "attach-ws",
        "ws-user",
        &[WORKSPACE_TOOL_NAME],
        &[(WORKSPACE_TOOL_NAME, WORKSPACE_TOOL_IMAGE, "")],
        &[WORKSPACE_TOOL_NAME],
    )?;
    let credential_file = write_credential_file("ws", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter =
        ChannelHttpProcess::start(&binary, &coordinator_addr, "attach-ws", &credential_file)?;

    let expected_sha = sha256_hex(ONE_PIXEL_PNG);
    let text = post_message_and_read_reply(
        &adapter.http_addr,
        "conv-ws",
        "attach-ws-1",
        &call_tool_directive(WORKSPACE_TOOL_NAME),
        Some(("image/png", ONE_PIXEL_PNG)),
    )?;
    // Exact trace: fake-llm emits `tool_use`, the coordinator runs
    // tool-workspace-read for real, its stdout is `{"content":
    // [{"type":"text","text":"saw image/png <sha>"}],"isError":false}`
    // (one manifest entry -> one content block), `tool_result_block`
    // (turn/mod.rs) extracts that single text verbatim into the
    // `tool_result`'s `content` field, and fake-llm's `last_message_has_
    // tool_result` rule then replies `"tool result received: <that text>"`.
    let expected = format!("tool result received: saw image/png {expected_sha}");
    assert_eq!(
        text, expected,
        "expected tool-workspace-read's reply to name the attachment's real sha256"
    );
    Ok(())
}

/// Negative control (spec §7's e2e list): a DISTINCT tool name
/// (`PLAIN_TOOL_NAME`, same image as `WORKSPACE_TOOL_NAME`), registered
/// WITHOUT the workspace-tool flag -- it must report zero files even
/// though the turn carries an attachment, proving the manifest flag (not
/// merely "this turn had an attachment") gates delivery. A distinct name
/// from test 5/7/8's `WORKSPACE_TOOL_NAME`, not a re-registration of the
/// same one, per fix round 1 finding 3 -- see `PLAIN_TOOL_NAME`'s own doc
/// comment above for why.
#[test]
fn the_same_tool_without_needs_workspace_sees_no_attachments() -> Result<()> {
    let _ring = broker_and_coordinator();
    let credential = seed_e2e_fixture(
        "attach-ws-neg",
        "ws-neg-user",
        &[PLAIN_TOOL_NAME],
        &[(PLAIN_TOOL_NAME, WORKSPACE_TOOL_IMAGE, "")],
    )?; // no --workspace-tool this time -> needs_workspace = false

    let credential_file = write_credential_file("ws-neg", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        "attach-ws-neg",
        &credential_file,
    )?;

    let text = post_message_and_read_reply(
        &adapter.http_addr,
        "conv-ws-neg",
        "attach-ws-neg-1",
        &call_tool_directive(PLAIN_TOOL_NAME),
        Some(("image/png", ONE_PIXEL_PNG)),
    )?;
    // Exact trace: needs_workspace: false -> build_job_spec adds no init
    // container regardless of the attachment -> tool-workspace-read finds
    // no manifest.json at all -> "saw 0 files", isError: false ->
    // "tool result received: saw 0 files".
    assert_eq!(
        text, "tool result received: saw 0 files",
        "a tool with needs_workspace: false must see no attachments even though this turn \
         carries one"
    );
    Ok(())
}

/// Positive control for the negative control above: the SAME
/// `needs_workspace: true` tool as test 5, but this turn carries NO
/// attachment at all -- the manifest is absent (never written, since
/// `needs_workspace: true && attachments non-empty` is the gate for even
/// adding the init container), and `tool-workspace-read` treats that
/// identically to an empty array, reporting zero files. Proves test 5's
/// sha256 match isn't a tautology of "this tool always reports something
/// resembling a hash" -- it genuinely depends on an attachment existing.
#[test]
fn the_same_workspace_tool_with_no_attachment_this_turn_reports_zero_files() -> Result<()> {
    let _ring = broker_and_coordinator();
    let credential = seed_e2e_fixture_with_workspace_tool(
        "attach-ws-empty",
        "ws-empty-user",
        &[WORKSPACE_TOOL_NAME],
        &[(WORKSPACE_TOOL_NAME, WORKSPACE_TOOL_IMAGE, "")],
        &[WORKSPACE_TOOL_NAME],
    )?;
    let credential_file = write_credential_file("ws-empty", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        "attach-ws-empty",
        &credential_file,
    )?;

    let text = post_message_and_read_reply(
        &adapter.http_addr,
        "conv-ws-empty",
        "attach-ws-empty-1",
        &call_tool_directive(WORKSPACE_TOOL_NAME),
        None,
    )?;
    // Exact trace: needs_workspace: true but attachments empty ->
    // build_job_spec adds no init container either (A7: `None` when there
    // is nothing to deliver) -> tool-workspace-read finds no manifest.json
    // -> "saw 0 files" -> "tool result received: saw 0 files". Identical
    // wire text to test 6's negative control, by construction -- the two
    // tests are proving two DIFFERENT things produce the same observable
    // "zero files" outcome (no attachment vs. needs_workspace: false),
    // which is exactly the point of pairing them as controls for each
    // other.
    assert_eq!(
        text, "tool result received: saw 0 files",
        "a needs_workspace: true tool called on a turn with NO attachment must still see zero \
         files (an absent manifest, never an init container run with nothing to feed)"
    );
    Ok(())
}

// ---------- test 8 (R-TA5): a forced workspace-prep failure ----------

/// The coordinator's own `KUBECLAW_WORKSPACE_INIT_IMAGE` env value this
/// cluster ships with (e2e/manifests/coordinator.yaml, A14) -- the value
/// `WorkspaceInitImageGuard` restores on drop. Hardcoded, matching every
/// other seed helper's own hardcoded `kubeclaw-coordinator:e2e` image
/// string in this suite (`support::seed_e2e_fixture`'s `--image=` literal).
const REAL_WORKSPACE_INIT_IMAGE: &str = "kubeclaw-coordinator:e2e";

/// A locally-pullable image already used elsewhere in this very file
/// (`probe_job_manifest`'s `BLOB_PROBE_SCRIPT` container, test 4 above) --
/// reused here, rather than building a brand-new throwaway image, as the
/// R-TA5 stand-in for a broken `kubeclaw-workspace-init` container.
/// `build_job_spec` (crates/coordinator/src/jobs/k8s/) gives this
/// container only `args: ["unpack-workspace", "<path>"]`, no `command`
/// override -- so with THIS image swapped in, the pod actually execs
/// `curl unpack-workspace <path>`, which curl rejects immediately (neither
/// argument is a URL it can dispatch) and exits non-zero without ever
/// reading stdin. No production code changes; see this test's own doc
/// comment for why this, not a race on the real `unpack-workspace`
/// binary's own stdin-timeout/attach-failure paths, is what gets swapped
/// in here.
const BROKEN_WORKSPACE_INIT_IMAGE: &str = "curlimages/curl:8.10.1";

/// RAII guard: restores `KUBECLAW_WORKSPACE_INIT_IMAGE` on the shared
/// `deployment/coordinator` to its real value and waits for a stable
/// rollout -- runs on `Drop`, including on a test panic/assertion
/// failure (unwind still runs `Drop`), so a failed run of the one test
/// that breaks this value never leaves the shared e2e cluster's
/// coordinator pointed at a non-functional init image for every test
/// that runs after it.
struct WorkspaceInitImageGuard;

impl Drop for WorkspaceInitImageGuard {
    fn drop(&mut self) {
        if let Err(e) = set_workspace_init_image(REAL_WORKSPACE_INIT_IMAGE) {
            // Loud on purpose: every later test would otherwise fail against a
            // coordinator still pointed at the broken init image.
            eprintln!(
                "WorkspaceInitImageGuard: FAILED to restore KUBECLAW_WORKSPACE_INIT_IMAGE \
                 to {REAL_WORKSPACE_INIT_IMAGE}; later tests will misbehave: {e:?}"
            );
        }
    }
}

fn set_workspace_init_image(image: &str) -> Result<()> {
    kubectl(&[
        "-n",
        NAMESPACE,
        "set",
        "env",
        "deployment/coordinator",
        &format!("KUBECLAW_WORKSPACE_INIT_IMAGE={image}"),
    ])?;
    restart_deployment_and_wait_stable("coordinator", "app=coordinator")
}

/// R-TA5 (controller ruling extending this milestone's e2e task): proves,
/// on the real cluster, that a `needs_workspace: true` tool call whose
/// init container cannot run still fails only THAT tool call -- an
/// opaque, per-call error the model sees -- and the turn otherwise
/// completes, rather than aborting the whole turn or silently dropping
/// the attachment.
///
/// How the failure is forced: `KUBECLAW_WORKSPACE_INIT_IMAGE` is a single
/// coordinator-wide config value (A14) -- there is no per-tool or
/// per-call way to break only one Job's own init container without
/// touching production code. The least-invasive option that needed none
/// is used instead: temporarily point this shared env var at
/// `BROKEN_WORKSPACE_INIT_IMAGE` (an image already pulled elsewhere in
/// this suite), restart `deployment/coordinator`, run exactly one turn
/// against it, then restore the real image via `WorkspaceInitImageGuard`
/// before any other test can observe the broken value. This is the same
/// "mutate shared cluster state for one test, restore via a guard"
/// pattern `install_render.rs`'s own `NamespaceGuard` and this suite's
/// `relax_tool_image_check_for_local_images` already use.
///
/// What this asserts, and why not the LITERAL opaque sentence: ANY
/// `JobResult::Error` (both `workspace_failed`'s fixed placeholder text
/// AND a real exit-code/log-tail from `interpret_completion`) is rendered
/// identically by `turn/mod.rs` as `"tool exited <code>: <tail>"` --
/// `curl unpack-workspace <path>` fails near-instantly, almost certainly
/// observed by `wait_for_init_container`'s poll loop as already
/// `Terminated` (kubelet's own status-sync cadence is coarser than
/// curl's near-instant exit, so the FIRST status this polls ever sees is
/// typically already terminal) -- which takes the real-exit-code branch,
/// not `workspace_failed`'s fixed "the tool's workspace could not be
/// prepared" sentence (that placeholder is reserved for a `wait_for_init_
/// container` polling error, an outright `attach` failure, or the 30s
/// `WORKSPACE_FEED_TIMEOUT` elapsing -- none of which this near-instant
/// failure reliably reaches without racing exact cluster timing in a way
/// that would make this test flaky). Both branches are real, product-code
/// `JobResult::Error` outcomes and both satisfy A6's actual contract
/// ("fails that tool call with an opaque tool error... the model sees");
/// asserting the common `"tool exited "` wrapper (and that the SUCCESS
/// text never appears) is what's actually deterministic to check here.
/// The narrower fixed-sentence branch is already covered without a
/// cluster by crates/coordinator/src/jobs/k8s/'s own unit tests (added
/// in tasks 1-4, e.g. the tests around `workspace_failed`'s literal text).
#[test]
fn a_broken_workspace_init_container_fails_only_that_tool_call_and_the_turn_completes() -> Result<()>
{
    let _ring = broker_and_coordinator();
    let credential = seed_e2e_fixture_with_workspace_tool(
        "attach-ws-broken",
        "ws-broken-user",
        &[WORKSPACE_TOOL_NAME],
        &[(WORKSPACE_TOOL_NAME, WORKSPACE_TOOL_IMAGE, "")],
        &[WORKSPACE_TOOL_NAME],
    )?;
    let credential_file = write_credential_file("ws-broken", &credential);

    // Fix round 1: the guard is constructed BEFORE the fallible swap
    // below, not after. `set_workspace_init_image` does two things that
    // can each fail independently (`kubectl set env`, then `restart_
    // deployment_and_wait_stable`) -- if the restart half failed/timed
    // out after the env var had ALREADY been patched, returning early via
    // `?` with the guard constructed only afterward would leave the
    // shared cluster's coordinator pointed at the broken image with
    // nothing left to restore it. Constructing the guard first means its
    // `Drop` runs (and re-asserts the real image) no matter which half of
    // the swap failed, or whether anything below it panics.
    let _restore = WorkspaceInitImageGuard;
    set_workspace_init_image(BROKEN_WORKSPACE_INIT_IMAGE)
        .context("failed to swap KUBECLAW_WORKSPACE_INIT_IMAGE to the broken stand-in image")?;

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        "attach-ws-broken",
        &credential_file,
    )?;

    let text = post_message_and_read_reply(
        &adapter.http_addr,
        "conv-ws-broken",
        "attach-ws-broken-1",
        &call_tool_directive(WORKSPACE_TOOL_NAME),
        Some(("image/png", ONE_PIXEL_PNG)),
    )?;
    // Exact trace: the broken init container makes `execute_call`
    // return a `JobResult::Error{exit_code, stderr_tail}` (either
    // `workspace_failed`'s fixed placeholder or `interpret_completion`'s
    // real exit code/log -- see this test's own doc comment above for
    // which one actually fires and why that's not pinned exactly);
    // `turn/mod.rs` turns ANY `JobResult::Error` into a `tool_result`
    // content block reading `"tool exited {exit_code}: {stderr_tail}"`,
    // `isError: true`; fake-llm's `last_message_has_tool_result` rule then
    // wraps it as `"tool result received: tool exited ...` -- so the turn
    // itself completed (a `done` SSE event was found at all --
    // `post_message_and_read_reply` already asserts that), and the tool
    // call inside it failed with an opaque, per-call error rather than
    // either silently succeeding or aborting the whole turn.
    assert!(
        text.starts_with("tool result received: tool exited"),
        "expected the broken workspace init container to surface as an opaque per-call tool \
         failure (\"tool result received: tool exited <code>: ...\"), got: {text}"
    );
    assert!(
        !text.contains("saw "),
        "the tool must not report success when its workspace could not be prepared, got: {text}"
    );
    Ok(())
}
