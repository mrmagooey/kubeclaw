// e2e/tests/small_interface_items.rs
//
// The small interface items end to end (docs/specs/2026-10-29-v2-small-interface-items.md): the configured output limit and the truncation
// marker (B), an on_turn_pre hook citation (A), the consume flag (D), a large PDF that reaches the reference capability by handle and is
// fetched by it DURING its on_attachment call (C, C17), the tier off, the tier on without a by_handle capability, and the admin PUT rule.
// Vehicles only: capability-echo (triggers `consume-me`, `emit-link`, and the in-call fetch) and fake-llm (`CUT_AT_LIMIT`, `COUNT_IMAGES`,
// `max_tokens` in /debug/calls). Not covered here, by design: Registered.limits (integration, channel_service.rs) and the over-ceiling 413
// (integration, blob_large.rs; the reference adapter's 8 MiB JSON body limit stops it first). Requires a cluster from `cd e2e &&
// ./cluster-up.sh`, images rebuilt from this branch, and capability-echo applied; run with `--test-threads=1`.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const CHANNEL: &str = "sii-http";
const USER: &str = "sii-user";
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "sii-admin";
const ADMIN_PW: &str = "sii-admin-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const LARGE_ENV: &str = "KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES";
const LIMIT_ENV: &str = "KUBECLAW_MAX_OUTPUT_TOKENS";
const LARGE_CEILING: &str = "8388608";
const OUTPUT_LIMIT: &str = "3000";
const MARKER: &str = "\n\n[reply cut off: output limit reached]";
const CITATION: &str = "https://docs.example.test/e2e-citation";
const ON_ATT: &str = "kubeclaw/on_attachment";
const ON_PRE: &str = "kubeclaw/on_turn_pre";
/// 5.5 MiB: just over the inline cap, and its base64 (7.3 MB) fits the reference adapter's 8 MiB JSON body limit.
const PDF_LEN: usize = 5_767_168;

fn pdf_bytes() -> Vec<u8> {
    (0..PDF_LEN).map(|i| (i % 251) as u8).collect()
}
fn sha_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// The value of an env var on the live coordinator Deployment ("" when absent).
fn live_env(name: &str) -> Result<String> {
    kubectl(&[
        "-n", NAMESPACE, "get", "deployment/coordinator", "-o",
        &format!("jsonpath={{.spec.template.spec.containers[0].env[?(@.name==\"{name}\")].value}}"),
    ])
    .map(|s| s.trim().to_string())
}

/// Brings the coordinator's two settings to what the suite needs (`large`: `Some(bytes)` sets, `None` removes), restarting only when
/// something differs. Called BEFORE any port-forward to the coordinator is opened.
fn ensure_coordinator_env(large: Option<&str>) -> Result<()> {
    let mut changes: Vec<String> = Vec::new();
    match large {
        Some(v) if live_env(LARGE_ENV)? != v => changes.push(format!("{LARGE_ENV}={v}")),
        None if !live_env(LARGE_ENV)?.is_empty() => changes.push(format!("{LARGE_ENV}-")),
        _ => {}
    }
    if live_env(LIMIT_ENV)? != OUTPUT_LIMIT {
        changes.push(format!("{LIMIT_ENV}={OUTPUT_LIMIT}"));
    }
    if changes.is_empty() {
        return Ok(());
    }
    let mut args: Vec<&str> = vec!["-n", NAMESPACE, "set", "env", "deployment/coordinator"];
    args.extend(changes.iter().map(String::as_str));
    kubectl(&args).context("kubectl set env on the coordinator")?;
    restart_deployment_and_wait_stable("coordinator", "app=coordinator")
}

/// The SQL that puts echo's registration back as it is now (or deletes it if absent); the same snapshot `task_complete_hook.rs` takes.
fn echo_restore_sql() -> Result<String> {
    let row = psql_scalar("SELECT hooks::text || '|' || coalesce(identity_claims::text, '') || '|' || uses::text || '|' || hook_config::text FROM capability_manifest WHERE name = 'echo'")?;
    if row.is_empty() {
        return Ok("DELETE FROM capability_manifest WHERE name = 'echo'".to_string());
    }
    let parts: Vec<&str> = row.splitn(4, '|').collect();
    ensure!(parts.len() == 4, "unexpected snapshot {row}");
    let claims = if parts[1].is_empty() { "NULL".to_string() } else { format!("'{}'::jsonb", parts[1].replace('\'', "''")) };
    Ok(format!(
        "UPDATE capability_manifest SET hooks = '{}', identity_claims = {claims}, uses = '{}'::jsonb, hook_config = '{}'::jsonb WHERE name = 'echo'",
        parts[0].replace('\'', "''"), parts[2].replace('\'', "''"), parts[3].replace('\'', "''")
    ))
}

/// Undoes what the suite changed on the shared cluster, pass or fail: its conversations and audit rows, the throwaway probe capability,
/// echo's registration, and (last) the coordinator's large-tier setting.
struct Restore {
    echo_sql: String,
}
impl Restore {
    fn sweep_conversations(&self) {
        let _ = psql_scalar(&format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"));
    }

    fn sweep(&self) {
        for sql in [
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM blob WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM authz_audit WHERE resource LIKE 'attachment:{CHANNEL}:%'"),
            "DELETE FROM capability_manifest WHERE name = 'sii_probe'".to_string(),
            self.echo_sql.clone(),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("small_interface_items cleanup failed ({sql}): {e:#}");
            }
        }
    }
}
impl Drop for Restore {
    fn drop(&mut self) {
        self.sweep();
        if let Err(e) = ensure_coordinator_env(Some(LARGE_CEILING)) {
            eprintln!("small_interface_items: FAILED to restore {LARGE_ENV}={LARGE_CEILING}; later tests will misbehave: {e:#}");
        }
    }
}

struct Suite {
    /// Replaced after any 413: the coordinator answers an over-limit upload before reading the body, which kills the adapter's blob
    /// port-forward (connection refused on every later upload), so the next request would 502 for a reason unrelated to the product.
    adapter: std::cell::RefCell<Option<ChannelHttpProcess>>,
    binary: std::path::PathBuf,
    credential_file: std::path::PathBuf,
    coord_url: String,
    fake_llm_pf: PortForward,
    _coord_pf: PortForward,
    _restore: Restore,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Suite {
    /// `large`: the coordinator's large-tier ceiling for this test (`None` = off). `hooks` / `hook_config`: echo's registration.
    fn start(large: Option<&str>, hooks: &[&str], hook_config: Value) -> Result<Self> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        ensure_control_plane()?;
        let _ring = shared_ring();
        // Snapshot BEFORE the restore guard exists and before anything changes, then guard first so a failure below still restores.
        let restore = Restore { echo_sql: echo_restore_sql()? };
        ensure_coordinator_env(large)?;
        if wait_for_deployment("capability-echo", Duration::from_secs(90)) != RolloutOutcome::Ready {
            bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready (is e2e/manifests/capability-echo.yaml applied?)");
        }
        restore.sweep_conversations();
        let credential = seed_e2e_fixture_with_capability_and(
            CHANNEL,
            USER,
            &["capability:echo", "tool:kubeclaw/read_attachment"],
            &[("echo", ECHO_ENDPOINT, hooks)],
            &["--capability-uses", r#"echo:{"attachments":true}"#],
        )?;
        // The seeder resets hook_config on conflict; set this suite's after it.
        psql_scalar(&format!("UPDATE capability_manifest SET hook_config = '{hook_config}'::jsonb WHERE name = 'echo'"))?;
        let credential_file = write_temp_credential("small-interface-items", &credential);
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let coord_url = format!("http://127.0.0.1:{}", coord_pf.local_port);
        let adapter = ChannelHttpProcess::start(&binary, &coord_url, CHANNEL, &credential_file)?;
        let fake_llm_pf = PortForward::start("fake-llm", 8080)?;
        Ok(Suite { adapter: std::cell::RefCell::new(Some(adapter)), binary, credential_file, coord_url, fake_llm_pf, _coord_pf: coord_pf, _restore: restore, _serial: serial })
    }

    /// One user message, optionally with one attachment `(mime, name, bytes)`; the raw status and SSE body.
    fn post(&self, conversation: &str, text: &str, attachment: Option<(&str, &str, &[u8])>) -> Result<(u16, String)> {
        let mut body = json!({"user": NATIVE_USER, "conversation": conversation, "text": text, "idempotency_key": unique("sii-key")});
        if let Some((mime, name, bytes)) = attachment {
            body["attachments"] = json!([{"mime": mime, "name": name, "data_base64": b64(bytes)}]);
        }
        let addr = self.adapter.borrow().as_ref().expect("adapter").http_addr.clone();
        let resp = reqwest::blocking::Client::new()
            .post(format!("http://{addr}/message"))
            .json(&body)
            .timeout(Duration::from_secs(300))
            .send()
            .context("POST /message")?;
        let status = resp.status().as_u16();
        let text = resp.text().context("reading the /message body")?;
        if status == 413 {
            // drop the old adapter (and its dead blob port-forward) before the replacement registers
            *self.adapter.borrow_mut() = None;
            *self.adapter.borrow_mut() = Some(ChannelHttpProcess::start(&self.binary, &self.coord_url, CHANNEL, &self.credential_file)?);
        }
        Ok((status, text))
    }

    /// The `done` event of a successful turn.
    fn say(&self, conversation: &str, text: &str, attachment: Option<(&str, &str, &[u8])>) -> Result<Value> {
        let (status, body) = self.post(conversation, text, attachment)?;
        ensure!((200..300).contains(&status), "channel-http returned {status}: {body}");
        parse_sse_events(&body).into_iter().find(|e| e["done"] == true).ok_or_else(|| anyhow!("no done event: {body}"))
    }

    /// Every `max_tokens` fake-llm has recorded for `/v1/messages`, oldest first.
    fn recorded_max_tokens(&self) -> Result<Vec<Value>> {
        Ok(fake_llm_call_list(self.fake_llm_pf.local_port)?
            .into_iter()
            .filter(|c| c["path"].as_str() == Some("/v1/messages"))
            .map(|c| c["max_tokens"].clone())
            .collect())
    }
}

fn text_of(done: &Value) -> &str {
    done["text"].as_str().unwrap_or_default()
}

#[test]
fn the_output_limit_reaches_the_model_call_and_a_cut_reply_ends_with_the_marker() -> Result<()> {
    let s = Suite::start(Some(LARGE_CEILING), &[], json!({}))?;
    let conv = unique("sii-limit");
    let plain = s.say(&conv, "hello limit", None)?;
    ensure!(!text_of(&plain).contains("reply cut off"), "control: an ordinary reply carries no marker: {}", text_of(&plain));
    let seen = s.recorded_max_tokens()?;
    ensure!(seen.last() == Some(&json!(3000)), "the model call carried the configured limit, not the 4096 default: {seen:?}");
    let cut = s.say(&conv, "CUT_AT_LIMIT", None)?;
    ensure!(text_of(&cut).ends_with(MARKER), "the cut reply ends with the marker: {:?}", text_of(&cut));
    ensure!(text_of(&cut).contains("partial reply that stopped at the output limit"), "{}", text_of(&cut));
    ensure!(text_of(&cut).matches("reply cut off").count() == 1, "the marker is appended once: {}", text_of(&cut));
    Ok(())
}

#[test]
fn an_on_turn_pre_link_reaches_the_end_frame_and_the_model_sees_link_text() -> Result<()> {
    let hc = json!({ON_PRE: {"include_text": true}});
    let s = Suite::start(Some(LARGE_CEILING), &[ON_PRE], hc)?;
    let done = s.say(&unique("sii-link"), "please emit-link now", None)?;
    ensure!(done["consulted_links"][0]["uri"] == CITATION, "the link reached the end frame: {done}");
    ensure!(done["consulted_links"][0]["title"] == "E2E citation", "{done}");
    ensure!(text_of(&done).contains(&format!("[link: {CITATION}]")), "fake-llm saw link text, not a raw block: {}", text_of(&done));
    ensure!(!text_of(&done).contains("resource_link"), "{}", text_of(&done));
    // control: without the trigger the same hook delivers no link
    let plain = s.say(&unique("sii-nolink"), "just text", None)?;
    ensure!(plain.get("consulted_links").is_none(), "no trigger, no link: {plain}");
    Ok(())
}

#[test]
fn a_consumed_image_is_not_sent_to_the_model_and_a_plain_one_is() -> Result<()> {
    let png: &[u8] = b"\x89PNG\r\n\x1a\n-sii-image";
    let s = Suite::start(Some(LARGE_CEILING), &[ON_ATT], json!({ON_ATT: {"mime": ["image/*"]}}))?;
    let conv = unique("sii-consume");
    let consumed = s.say(&conv, "COUNT_IMAGES", Some(("image/png", "consume-me", png)))?;
    ensure!(text_of(&consumed) == "images in this turn: 0", "the consumed image was withheld: {}", text_of(&consumed));
    // the label and the handle stay: the message was persisted with its attachment
    let linked = psql_scalar(&format!(
        "SELECT count(*) FROM message_attachment ma JOIN message m ON m.id = ma.message_id JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv}'"
    ))?;
    ensure!(linked.trim() == "1", "the consumed attachment is still bound to its message: {linked}");
    // positive control: the same image under another name stays inline, so the probe can see an image
    let kept = s.say(&unique("sii-keep"), "COUNT_IMAGES", Some(("image/png", "plain.png", png)))?;
    ensure!(text_of(&kept) == "images in this turn: 1", "the control image is inline: {}", text_of(&kept));
    Ok(())
}

#[test]
fn a_large_pdf_reaches_the_hook_by_handle_and_the_hook_fetches_it_during_its_call() -> Result<()> {
    let bytes = pdf_bytes();
    let (sha, handle) = (sha_hex(&bytes), format!("att_{}", &sha_hex(&bytes)[..12]));
    // 1. The tier is on, but no registered capability opted in with by_handle: refused at upload, nothing stored.
    let s = Suite::start(Some(LARGE_CEILING), &[ON_ATT], json!({ON_ATT: {"mime": ["application/pdf", "image/*"]}}))?;
    let conv = unique("sii-large");
    // the unhandled-item test uploads these same bytes (stored, then refused at layer 2): clear that blob so the zero below is this refusal's own
    psql_scalar(&format!("DELETE FROM blob WHERE channel_instance_id = '{CHANNEL}' AND sha256 = '{sha}'"))?;
    let (status, body) = s.post(&conv, "here is the report", Some(("application/pdf", "report.pdf", &bytes)))?;
    ensure!(status == 413 && body.contains("attachment exceeds the 5242880-byte ceiling"), "no by_handle capability: {status} {body}");
    ensure!(psql_scalar(&format!("SELECT count(*) FROM blob WHERE channel_instance_id = '{CHANNEL}' AND sha256 = '{sha}'"))?.trim() == "0", "nothing was stored for the refused upload");
    // 2. Register the opt-in: the same upload is accepted, echo gets a handle and no bytes, and fetches the file while the hook runs.
    psql_scalar(&format!(
        "UPDATE capability_manifest SET hook_config = '{}'::jsonb WHERE name = 'echo'",
        json!({ON_ATT: {"by_handle": true, "mime": ["application/pdf", "image/*"]}})
    ))?;
    let done = s.say(&conv, "here is the report", Some(("application/pdf", "report.pdf", &bytes)))?;
    let reply = text_of(&done);
    ensure!(
        reply.contains(&format!("fetched-by-hook {handle} {PDF_LEN} sha256={sha}")),
        "echo fetched the large file by handle mid-call and its digest equals the upload's: {reply}"
    );
    ensure!(reply.contains("echo attachment application/pdf 5767168"), "echo described the block from its declared size: {reply}");
    let pending = psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE verdict = 'allow' AND reason = 'message_id=pending' AND via = 'capability:echo' AND resource LIKE 'attachment:{CHANNEL}:{conv}:{handle}'"
    ))?;
    ensure!(pending.trim() == "1", "one allow row for the in-flight fetch: {pending}");
    // 3. The message was stored with the file; a later turn has neither a document nor the bytes, only the label.
    let later = s.say(&conv, "COUNT_MEDIA", None)?;
    ensure!(text_of(&later) == "media top_level_documents=0 nested_documents=0", "later turn: {}", text_of(&later));
    let bound = psql_scalar(&format!(
        "SELECT count(*) FROM message_attachment ma JOIN message m ON m.id = ma.message_id JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv}' AND ma.sha256 = '{sha}'"
    ))?;
    ensure!(bound.trim() == "1", "the large file is bound to its message: {bound}");
    // 4. A small PDF in the same suite still takes the inline path (positive control for the whole file).
    let small = s.say(&unique("sii-small"), "small one", Some(("application/pdf", "tiny.pdf", b"%PDF-1.7 tiny")))?;
    ensure!(!text_of(&small).contains("fetched-by-hook"), "an inline item is not fetched by handle: {}", text_of(&small));
    Ok(())
}

#[test]
fn with_the_tier_off_a_large_upload_is_413_even_with_an_opted_in_capability() -> Result<()> {
    let bytes = pdf_bytes();
    let s = Suite::start(None, &[ON_ATT], json!({ON_ATT: {"by_handle": true, "mime": ["application/pdf"]}}))?;
    ensure!(live_env(LARGE_ENV)?.is_empty(), "the tier is off for this test");
    let (status, body) = s.post(&unique("sii-off"), "here is the report", Some(("application/pdf", "report.pdf", &bytes)))?;
    ensure!(status == 413 && body.contains("attachment exceeds the 5242880-byte ceiling"), "tier off: {status} {body}");
    // control: exactly the same suite accepts an inline-size PDF
    let (status, body) = s.post(&unique("sii-off-small"), "small", Some(("application/pdf", "tiny.pdf", b"%PDF-1.7 tiny")))?;
    ensure!(status == 200, "an inline PDF is still accepted with the tier off: {status} {body}");
    Ok(())
}

fn drop_probe() {
    if let Err(e) = psql_scalar("DELETE FROM capability_manifest WHERE name = 'sii_probe'") {
        eprintln!("small_interface_items: dropping sii_probe failed: {e:#}");
    }
}
/// Removes the throwaway probe capability the admin test registers, pass or fail.
struct ProbeCleanup;
impl Drop for ProbeCleanup {
    fn drop(&mut self) {
        drop_probe();
    }
}

#[test]
fn the_admin_put_accepts_by_handle_on_on_attachment_and_refuses_it_elsewhere_with_the_exact_text() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let _cleanup = ProbeCleanup; // also drops a probe left by a killed run
    drop_probe();
    let manifest = |hook: &str, cfg: Value| {
        json!({"name": "sii_probe", "image": format!("registry.example/sii_probe@sha256:{}", "0".repeat(64)), "endpoint": ECHO_ENDPOINT,
               "credentials": [], "hooks": [hook], "hook_config": {hook: cfg}})
    };
    let put = |m: &Value| -> Result<(bool, String, String)> {
        let file = std::env::temp_dir().join(format!("kubeclaw-e2e-sii-{}.json", std::process::id()));
        std::fs::write(&file, m.to_string())?;
        let r = run_admin_cli(&admin.binary, &admin.addr, &["registry", "put", "capability", "--file", file.to_str().unwrap(), "--token", &admin.token], None);
        let _ = std::fs::remove_file(&file);
        r
    };
    let (ok, _out, err) = put(&manifest("kubeclaw.on_turn_pre", json!({"by_handle": true})))?;
    ensure!(!ok, "by_handle on on_turn_pre must be refused");
    ensure!(
        err.contains("hook_config by_handle is only allowed on kubeclaw.on_attachment, not kubeclaw.on_turn_pre"),
        "the exact text: {err}"
    );
    let (ok, _out, err) = put(&manifest("kubeclaw.on_attachment", json!({"by_handle": true})))?;
    ensure!(ok, "by_handle on on_attachment is accepted: {err}");
    let stored = admin.json(&["registry", "get", "capability", "--name", "sii_probe"])?;
    ensure!(stored["hook_config"]["kubeclaw.on_attachment"]["by_handle"] == true, "round-trips: {stored}");
    Ok(())
}

#[test]
fn the_marker_belongs_to_the_cut_response_only_and_is_stored_once() -> Result<()> {
    let s = Suite::start(Some(LARGE_CEILING), &[], json!({}))?;
    let conv = unique("sii-cut2");
    s.say(&conv, "CUT_AT_LIMIT", None)?;
    let again = s.say(&conv, "hello again", None)?;
    ensure!(!text_of(&again).ends_with(MARKER), "the marker belongs to the cut response only, not the next turn: {}", text_of(&again));
    // stored in history and replayed (documented): exactly one assistant row carries it
    let stored = psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id WHERE c.channel_instance_id = '{CHANNEL}' \
         AND c.conversation_ref = '{conv}' AND m.role = 'assistant' AND m.content::text LIKE '%reply cut off: output limit reached%'"
    ))?;
    ensure!(stored.trim() == "1", "exactly one stored assistant row carries the marker: {stored}");
    Ok(())
}

#[test]
fn a_large_item_nobody_handles_fails_with_the_fixed_text_and_stores_no_message() -> Result<()> {
    let bytes = pdf_bytes();
    // an opted-in capability whose mime filter does NOT admit PDFs: the upload is accepted (a by_handle hook exists) but nothing handles it
    let s = Suite::start(Some(LARGE_CEILING), &[ON_ATT], json!({ON_ATT: {"by_handle": true, "mime": ["image/*"]}}))?;
    let conv = unique("sii-unhandled");
    let done = s.say(&conv, "here is the report", Some(("application/pdf", "report.pdf", &bytes)))?;
    // channel-http renders a turn error as its Debug form (see attachments.rs)
    ensure!(
        text_of(&done).contains(r#"message: "This file is too large to process here.""#) && text_of(&done).contains(r#"code: "turn_error""#),
        "layer 2 refusal: {done}"
    );
    let rows = psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id WHERE c.channel_instance_id = '{CHANNEL}' \
         AND c.conversation_ref = '{conv}' AND m.role = 'user'"
    ))?;
    ensure!(rows.trim() == "0", "the refused message is not in the history: {rows}");
    // positive control: a small text-only message on the same conversation is stored, so the conversation and the query are real
    s.say(&conv, "a plain follow-up", None)?;
    let rows = psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id WHERE c.channel_instance_id = '{CHANNEL}' \
         AND c.conversation_ref = '{conv}' AND m.role = 'user'"
    ))?;
    ensure!(rows.trim() == "1", "control: the follow-up is the one stored user row: {rows}");
    Ok(())
}

#[test]
fn read_attachment_refuses_a_large_handle_by_size() -> Result<()> {
    let bytes = pdf_bytes();
    let handle = format!("att_{}", &sha_hex(&bytes)[..12]);
    let s = Suite::start(Some(LARGE_CEILING), &[ON_ATT], json!({ON_ATT: {"by_handle": true, "mime": ["application/pdf"]}}))?;
    let conv = unique("sii-read");
    s.say(&conv, "here is the report", Some(("application/pdf", "report.pdf", &bytes)))?;
    let args = json!({"handle": handle}).to_string();
    let r = s.say(&conv, &format!("CALL_TOOL:kubeclaw/read_attachment:{args}"), None)?;
    ensure!(text_of(&r).contains("attachment_too_large_to_read"), "read_attachment refused by size: {}", text_of(&r));
    Ok(())
}
