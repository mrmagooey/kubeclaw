// e2e/tests/attachment_hook_contract.rs
//
// The attachment-hook contract update (docs/specs/2026-10-19-v2-attachment-hook-contract.md §9):
// - capability-echo declared with the DOTTED `kubeclaw.on_attachment` and a `hook_config` audio-only
//   MIME filter: an image + audio message reaches echo as ONE attachment, the audio, with its `name`
//   and its `index` in the original list (so the image at index 0 leaves a gap).
// - an attachment named `fail-user-message` makes echo return `isError` with
//   `_meta["kubeclaw/user_message"]`; the channel's error text is `echo: <message>` (the label is the REGISTERED capability name, not the deployment's).
// - inbound documents (docs/specs/2026-10-22-v2-inbound-documents.md): a PDF reaches echo as a `document` block when its
//   `hook_config` mime filter names `application/pdf`; an uncovered PDF now reaches the model natively (see `attachments.rs`),
//   while an uncovered `.docx` (a type the provider never reads) is refused with the static `turn_error`.
// - a hook payload over the 8 MiB ceiling (16 equal documents) is refused with the static size `turn_error`, echo never called.
// The gateway `/mcp` refusal of the dotted hook name lives next to the existing slash case in
// tests/capability_composition.rs (it needs that file's broker/summarise helpers).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with e2e/manifests/capability-echo.yaml applied,
// and must run with `--test-threads=1`. Every test calls `ensure_control_plane()` and uses fresh users.
mod support;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};

use support::*;

const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// A minimal valid 1x1 PNG (same bytes as tests/attachments.rs).
const ONE_PIXEL_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];
const AUDIO_BYTES: &[u8] = b"pretend-this-is-a-wav-file-1234";

fn temp_file(name: &str, contents: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-attachment-hook-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut f| f.write_all(contents.as_bytes()))
        .expect("write temp file");
    path
}

fn echo_ready() -> Result<()> {
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    Ok(())
}

/// A logged-in admin CLI session against the e2e coordinator.
struct Admin {
    binary: std::path::PathBuf,
    addr: String,
    token: String,
    _pf: Vec<PortForward>,
}

impl Admin {
    fn start(tag: &str) -> Result<Admin> {
        let pg_pf = PortForward::start("postgres", 5432)?;
        let database_url = format!(
            "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
            pg_pf.local_port
        );
        let username = format!("hook-admin-{tag}");
        let password = "correct-horse-battery-hook-e2e";
        seed_local_admin_if_missing(&database_url, &username, password)
            .context("seeding the hook-contract admin")?;
        let admin_pf = PortForward::start("coordinator", 9002)?;
        let addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
        let binary = admin_cli_binary()?;
        let (ok, token, stderr) = run_admin_cli(
            &binary,
            &addr,
            &["login", "--username", &username, "--password-stdin"],
            Some(&format!("{password}\n")),
        )?;
        if !ok {
            bail!("kubeclaw-admin login failed: {stderr}");
        }
        Ok(Admin {
            binary,
            addr,
            token,
            _pf: vec![pg_pf, admin_pf],
        })
    }

    /// `registry put capability` of a capability-echo manifest declaring `hooks` and, when given, `hook_config`.
    fn put_echo(&self, hooks: Value, hook_config: Option<Value>) -> Result<()> {
        let mut manifest = json!({
            "name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"),
            "endpoint": ECHO_ENDPOINT, "credentials": [], "hooks": hooks,
        });
        if let Some(c) = hook_config {
            manifest["hook_config"] = c;
        }
        let file = temp_file("echo-manifest", &manifest.to_string());
        let result = run_admin_cli(
            &self.binary,
            &self.addr,
            &[
                "registry",
                "put",
                "capability",
                "--file",
                file.to_str().unwrap(),
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = std::fs::remove_file(&file);
        let (ok, _out, stderr) = result?;
        if !ok {
            bail!("registry put capability echo failed: {stderr}");
        }
        Ok(())
    }
}

/// On drop, puts echo back to a plain manifest (slash `on_attachment`, no `hook_config`), so a
/// filter or a dotted declaration never leaks into the suites that run after this one.
struct RestoreEcho<'a>(&'a Admin);

impl Drop for RestoreEcho<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.0.put_echo(json!(["kubeclaw/on_attachment"]), None) {
            eprintln!("RestoreEcho: restoring echo's manifest failed: {e:#}");
        }
    }
}

/// Seeds a fresh user and channel with echo registered (slash spelling, no filter), runs `register`
/// (the admin `registry put` that makes the manifest the test needs), posts one message with
/// `attachments` (channel-http's `{mime, data_base64, name?}`) and returns the final `done` text.
fn send_with(
    tag: &str,
    attachments: Value,
    register: impl FnOnce() -> Result<()>,
) -> Result<String> {
    let credential = seed_e2e_fixture_with_capability(
        tag,
        &format!("{tag}-user"),
        &["capability:echo"],
        &[("echo", ECHO_ENDPOINT, &["kubeclaw/on_attachment"])],
    )?;
    register()?;
    let credential_file = temp_file(&format!("{tag}-credential"), &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(&binary, &coordinator_addr, tag, &credential_file)?;
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&json!({
            "user": "e2e-user",
            "conversation": format!("conv-{tag}"),
            "text": "look at these",
            "idempotency_key": format!("{tag}-1"),
            "attachments": attachments,
        }))
        .timeout(Duration::from_secs(120))
        .send()
        .context("POST /message failed")?;
    let status = resp.status();
    let body = resp.text()?;
    assert!(
        status.is_success(),
        "channel-http returned {status}: {body}"
    );
    let events = parse_sse_events(&body);
    let done = events
        .iter()
        .find(|e| e["done"] == true)
        .ok_or_else(|| anyhow!("HARNESS_BROKEN: no done event in SSE stream: {body}"))?;
    let _ = std::fs::remove_file(&credential_file);
    Ok(done["text"].as_str().unwrap_or_default().to_string())
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Dotted `kubeclaw.on_attachment` + an audio-only `hook_config` filter: echo is called with ONE
/// attachment, the audio, which keeps its original index 1 and its name. The image is not sent to
/// echo at all (the PNG's name never appears in echo's report).
#[test]
fn a_dotted_on_attachment_with_an_audio_filter_receives_only_the_audio_by_name_and_index(
) -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = Admin::start("filter")?;
    let _restore = RestoreEcho(&admin);
    let text = send_with(
        "hook-filter",
        json!([
            {"mime": "image/png", "data_base64": b64(ONE_PIXEL_PNG), "name": "photo.png"},
            {"mime": "audio/wav", "data_base64": b64(AUDIO_BYTES), "name": "memo.wav"},
        ]),
        || {
            admin.put_echo(
                json!(["kubeclaw.on_attachment"]),
                Some(json!({"kubeclaw.on_attachment": {"mime": ["audio/*"]}})),
            )
        },
    )?;
    assert!(
        text.contains("attachments received: 1"),
        "echo must receive exactly one attachment, got: {text}"
    );
    assert!(
        text.contains("[1] name=memo.wav mimeType=audio/wav"),
        "the audio keeps its original index (1) and its name, got: {text}"
    );
    assert!(
        !text.contains("photo.png") && !text.contains("image/png"),
        "the filtered-out image must not reach echo, got: {text}"
    );
    Ok(())
}

/// Echo answers after 35 s, inside a 40 s `budget_secs`. Under the old 30 s capability call timeout the client cut the call
/// and the turn failed; with the 120 s timeout the slow answer arrives and the turn completes
/// (docs/specs/2026-11-12-v2-capability-call-timeout-120s.md section 4).
#[test]
fn a_hook_with_a_forty_second_budget_that_answers_after_thirty_five_seconds_completes_the_turn(
) -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = Admin::start("long-budget")?;
    let _restore = RestoreEcho(&admin);
    let started = std::time::Instant::now();
    let text = send_with(
        "hook-long-budget",
        json!([{"mime": "audio/wav", "data_base64": b64(AUDIO_BYTES), "name": "sleep-35"}]),
        || {
            admin.put_echo(
                json!(["kubeclaw.on_attachment"]),
                Some(json!({"kubeclaw.on_attachment": {"mime": ["audio/*"], "budget_secs": 40}})),
            )
        },
    )?;
    let elapsed = started.elapsed();
    assert!(
        text.contains("attachments received: 1") && text.contains("name=sleep-35"),
        "echo's slow answer must reach the turn, got: {text}"
    );
    assert!(
        elapsed >= Duration::from_secs(35),
        "the turn must have waited for echo's 35 s answer, took {elapsed:?}"
    );
    Ok(())
}

/// An attachment named `fail-user-message` makes echo answer `isError` with a user message; the
/// channel's turn error carries `echo: <message>` instead of the generic text.
#[test]
fn a_failing_hook_with_a_user_message_surfaces_it_to_the_channel_labelled_with_the_registered_capability_name(
) -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = Admin::start("usermsg")?;
    let _restore = RestoreEcho(&admin);
    let text = send_with(
        "hook-usermsg",
        json!([{"mime": "audio/wav", "data_base64": b64(AUDIO_BYTES), "name": "fail-user-message"}]),
        || admin.put_echo(json!(["kubeclaw.on_attachment"]), None),
    )?;
    // channel-http renders a turn error as its Debug form: `Error { code: "turn_error", message: "..." }`.
    assert!(
        text.contains(r#"code: "turn_error""#)
            && text.contains(
                r#"message: "echo: the echo capability refused this attachment on request""#
            ),
        "the hook's user message must reach the channel as `echo: <message>`, got: {text}"
    );
    Ok(())
}

/// A tiny stand-in for a PDF: the platform never inspects the bytes (spec 8), only the declared type matters.
const PDF_BYTES: &[u8] = b"%PDF-1.7 pretend report body";

/// G5a (inbound documents spec 4-6): echo declared with the dotted hook and a `hook_config` mime filter naming `application/pdf`
/// is sent the PDF as a `document` block, keeps its name and original index, and its text covers the document so the turn
/// completes with the echoed proof in the reply.
#[test]
fn a_pdf_reaches_a_hook_whose_filter_names_it_and_its_text_covers_the_document() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = Admin::start("docpos")?;
    let _restore = RestoreEcho(&admin);
    let text = send_with(
        "hook-docpos",
        json!([{"mime": "application/pdf", "data_base64": b64(PDF_BYTES), "name": "report.pdf"}]),
        || {
            admin.put_echo(
                json!(["kubeclaw.on_attachment"]),
                Some(json!({"kubeclaw.on_attachment": {"mime": ["application/pdf"]}})),
            )
        },
    )?;
    assert!(
        text.contains(&format!(
            "echo attachment application/pdf {}",
            PDF_BYTES.len()
        )),
        "echo must be sent the PDF and its proof spliced into the reply, got: {text}"
    );
    assert!(
        text.contains("[0] name=report.pdf mimeType=application/pdf"),
        "the document block keeps its name and index, got: {text}"
    );
    Ok(())
}

/// The opt-in negative and the refusal in one: echo is registered and granted but its manifest has NO `mime` filter, which means
/// images and audio only, so it is never sent the `.docx` and no capability covers it. A `.docx` is the type the provider never
/// reads natively, which keeps this negative (the PDF case moved to `attachments.rs`: an uncovered PDF now reaches the model). The
/// channel gets the static refusal as a `turn_error` (channel-http renders it into the done event's `text` as
/// `Error { code: "turn_error", message: "..." }`; there is no `error` field). The positive test above is the control.
#[test]
fn a_docx_with_only_an_absent_filter_hook_is_refused_with_the_static_text() -> Result<()> {
    const DOCX_MIME: &str =
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
    const DOCX_BYTES: &[u8] = b"PK\x03\x04 pretend word file";
    ensure_control_plane()?;
    echo_ready()?;
    let admin = Admin::start("docneg")?;
    let _restore = RestoreEcho(&admin);
    let text = send_with(
        "hook-docneg",
        json!([{"mime": DOCX_MIME, "data_base64": b64(DOCX_BYTES), "name": "report.docx"}]),
        || admin.put_echo(json!(["kubeclaw/on_attachment"]), None),
    )?;
    assert!(
        text.contains(r#"code: "turn_error""#)
            && text.contains(
                r#"message: "document attachments need a capability whose on_attachment mime filter covers them; none is enabled""#
            ),
        "the static document refusal must reach the channel as a turn_error, got: {text}"
    );
    assert!(
        !text.contains("echo attachment"),
        "echo must not have been sent the document, got: {text}"
    );
    assert!(
        !text.contains("report.docx"),
        "the refusal must not echo the filename, got: {text}"
    );
    Ok(())
}

/// `n` equal-size JSON documents of `raw` bytes each, distinct so every one is its own blob.
fn ceiling_attachments(n: usize, raw: usize) -> Value {
    Value::Array(
        (0..n)
            .map(|i| {
                let mut bytes = vec![b'x'; raw];
                bytes[..8].copy_from_slice(format!("{i:08}").as_bytes());
                json!({"mime": "application/json", "data_base64": b64(&bytes), "name": format!("d{i:02}.json")})
            })
            .collect(),
    )
}

/// Spec 4.5: a matching-hook payload over the 8 MiB ceiling is refused with the static size text, and echo is never called.
/// 16 equal documents are sized so the channel-http request body (limit 8 MiB) fits but the per-capability hook payload (which
/// carries `type`, `index`, `sha256` and `size` per attachment on top of the same base64) does not.
#[test]
fn documents_over_the_hook_payload_ceiling_are_refused_with_the_static_size_text() -> Result<()> {
    const N: usize = 16;
    const LIMIT: usize = 8 * 1024 * 1024;
    // `send_with` posts {"user","conversation","text","idempotency_key","attachments"}; only the length matters.
    let body_len_for = |raw: usize| {
        json!({"user": "e2e-user", "conversation": "conv-hook-doccap", "text": "look at these",
               "idempotency_key": "hook-doccap-1", "attachments": ceiling_attachments(N, raw)})
        .to_string()
        .len()
    };
    // The body length is linear in `raw` (a multiple of 3), so solve for the largest `raw` under `LIMIT - 256` from two probes.
    // Probes stay above the fixture's 8-byte index prefix.
    const PROBE: usize = 3 * 1024;
    let (at_a, at_b) = (body_len_for(PROBE), body_len_for(PROBE + 3));
    let per_step = at_b - at_a; // bytes added per +3 raw bytes across all N documents
    let mut raw = PROBE + (LIMIT - 256 - at_a) / per_step * 3;
    while body_len_for(raw) > LIMIT - 256 {
        raw -= 3;
    }
    let body_len = body_len_for(raw);
    assert!(
        body_len + N * 100 > LIMIT,
        "HARNESS_BROKEN: no fixture size fits the request body ({body_len} <= {LIMIT}) yet overflows the hook payload \
         (body + {N}*100 = {} <= {LIMIT})",
        body_len + N * 100
    );
    ensure_control_plane()?;
    echo_ready()?;
    let admin = Admin::start("doccap")?;
    let _restore = RestoreEcho(&admin);
    let text = send_with("hook-doccap", ceiling_attachments(N, raw), || {
        admin.put_echo(
            json!(["kubeclaw.on_attachment"]),
            Some(json!({"kubeclaw.on_attachment": {"mime": ["application/*"]}})),
        )
    })?;
    assert!(
        text.contains(r#"code: "turn_error""#)
            && text.contains(
                r#"message: "the attachments in this message are too large to send to a capability together; send them in separate messages""#
            ),
        "the static size text must reach the channel as a turn_error, got: {text}"
    );
    assert!(
        !text.contains("echo attachment"),
        "echo must not have been called, got: {text}"
    );
    Ok(())
}
