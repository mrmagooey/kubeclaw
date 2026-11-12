// e2e/tests/retained_attachment_text.rs
//
// Retained attachment text end to end (docs/specs/2026-11-08-v2-retained-attachment-text.md section 12): a capability-echo `on_attachment`
// hook that the operator opted in with hook_config.retain returns `_meta["kubeclaw/retain"]` for an attachment named `retain-me` or
// `retain-big`; the coordinator stores it with the attachment; a LATER turn reads it back with kubeclaw/read_attachment where the bytes
// path refuses (a 5.5 MiB PDF) or on `text: true`. Vehicles only: capability-echo (`retain-me`, `retain-big`, the in-call by-handle fetch)
// and fake-llm (`CALL_TOOL:` and its "tool result received: <JSON>" reply). Not covered here, by design: retraction and erase (they need
// adapter retraction support and a read of the table; pinned at store and coordinator integration level). Requires a cluster from
// `cd e2e && ./cluster-up.sh`, the coordinator, capability-echo and fake-llm images rebuilt from this branch, capability-echo applied;
// run with `--test-threads=1`.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const CHANNEL: &str = "rat-http";
const USER: &str = "rat-user";
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "rat-admin";
const ADMIN_PW: &str = "rat-admin-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const LARGE_ENV: &str = "KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES";
const LARGE_CEILING: &str = "8388608";
const ON_ATT: &str = "kubeclaw/on_attachment";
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

/// Turns the large-attachment tier on (the coordinator restarts only when the ceiling differs). Called BEFORE any port-forward to the coordinator.
fn ensure_large_tier() -> Result<()> {
    if live_env(LARGE_ENV)? == LARGE_CEILING {
        return Ok(());
    }
    kubectl(&["-n", NAMESPACE, "set", "env", "deployment/coordinator", &format!("{LARGE_ENV}={LARGE_CEILING}")])
        .context("kubectl set env on the coordinator")?;
    restart_deployment_and_wait_stable("coordinator", "app=coordinator")
}

fn temp_manifest(contents: &str) -> std::path::PathBuf {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = std::env::temp_dir().join(format!("kubeclaw-e2e-rat-restore-{}", std::process::id()));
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

/// Undoes what the suite changed on the shared cluster, pass or fail: its conversations, blobs and audit rows, the throwaway probe
/// capability, and echo's registration (put back through the admin CLI, whose exit status is checked; the same pattern as
/// `RestoreEcho` in parallel_tool_calls.rs).
struct Restore {
    binary: std::path::PathBuf,
    addr: String,
    token: String,
    /// `None` = confirmed absent (delete on drop); `Some(m)` = put `m` back.
    original: Option<Value>,
}
impl Restore {
    /// Snapshots echo's registration; an unreadable snapshot is an error, so nothing is modified without a way back.
    fn snapshot(admin: &AdminSession) -> Result<Self> {
        let original = match admin.json(&["registry", "get", "capability", "--name", "echo"]) {
            Ok(mut v) => {
                if let Some(o) = v.as_object_mut() {
                    o.remove("health"); // served, not part of the manifest
                }
                Some(v)
            }
            Err(e) if format!("{e:#}").contains("not found:") => None,
            Err(e) => bail!("snapshot of echo's registration failed; refusing to modify it without a way back: {e:#}"),
        };
        Ok(Restore { binary: admin.binary.clone(), addr: admin.addr.clone(), token: admin.token.clone(), original })
    }
    fn sweep_conversations(&self) {
        let _ = psql_scalar(&format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"));
    }
    fn sweep(&self) {
        for sql in [
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM blob WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM authz_audit WHERE resource LIKE 'attachment:{CHANNEL}:%'"),
            "DELETE FROM capability_manifest WHERE name = 'rat_probe'".to_string(),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("retained_attachment_text cleanup failed ({sql}): {e:#}");
            }
        }
        let result = match &self.original {
            Some(m) => {
                let file = temp_manifest(&m.to_string());
                let r = run_admin_cli(
                    &self.binary,
                    &self.addr,
                    &["registry", "put", "capability", "--file", file.to_str().unwrap(), "--token", &self.token],
                    None,
                );
                let _ = std::fs::remove_file(&file);
                r
            }
            None => run_admin_cli(&self.binary, &self.addr, &["registry", "delete", "capability", "--name", "echo", "--token", &self.token], None),
        };
        match result {
            Ok((true, _, _)) => {}
            Ok((false, _, stderr)) => eprintln!("retained_attachment_text: RESTORING echo's registration was REJECTED, echo may be left modified: {stderr}"),
            Err(e) => eprintln!("retained_attachment_text: restoring echo's registration failed, echo may be left modified: {e:#}"),
        }
    }
}
impl Drop for Restore {
    fn drop(&mut self) {
        self.sweep();
    }
}

struct Suite {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
    _credential_file: std::path::PathBuf,
    // Declared before `_admin` so the restore runs while the admin port-forward is still up.
    _restore: Restore,
    _admin: AdminSession,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Suite {
    /// echo registered with `hooks` and `hook_config`, the large tier on, alice (`rat-user`) granted echo, read_attachment and list_attachments.
    fn start(hooks: &[&str], hook_config: Value) -> Result<Self> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        ensure_control_plane()?;
        let _ring = shared_ring();
        // Snapshot BEFORE the restore guard exists and before anything changes, then guard first so a failure below still restores.
        ensure_large_tier()?;
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        let restore = Restore::snapshot(&admin)?;
        if wait_for_deployment("capability-echo", Duration::from_secs(90)) != RolloutOutcome::Ready {
            bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready (is e2e/manifests/capability-echo.yaml applied?)");
        }
        restore.sweep_conversations();
        let credential = seed_e2e_fixture_with_capability_and(
            CHANNEL,
            USER,
            &["capability:echo", "tool:kubeclaw/read_attachment", "tool:kubeclaw/list_attachments"],
            &[("echo", ECHO_ENDPOINT, hooks)],
            &["--capability-uses", r#"echo:{"attachments":true}"#],
        )?;
        // The seeder resets hook_config on conflict; set this suite's after it.
        psql_scalar(&format!("UPDATE capability_manifest SET hook_config = '{hook_config}'::jsonb WHERE name = 'echo'"))?;
        let credential_file = write_temp_credential("retained-attachment-text", &credential);
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let coord_url = format!("http://127.0.0.1:{}", coord_pf.local_port);
        let adapter = ChannelHttpProcess::start(&binary, &coord_url, CHANNEL, &credential_file)?;
        Ok(Suite { adapter, _coord_pf: coord_pf, _credential_file: credential_file, _restore: restore, _admin: admin, _serial: serial })
    }

    /// One user message, optionally with one attachment `(mime, name, bytes)`; the `done` event of a successful turn.
    fn say(&self, conversation: &str, text: &str, attachment: Option<(&str, &str, &[u8])>) -> Result<Value> {
        let mut body = json!({"user": NATIVE_USER, "conversation": conversation, "text": text, "idempotency_key": unique("rat-key")});
        if let Some((mime, name, bytes)) = attachment {
            body["attachments"] = json!([{"mime": mime, "name": name, "data_base64": b64(bytes)}]);
        }
        let resp = reqwest::blocking::Client::new()
            .post(format!("http://{}/message", self.adapter.http_addr))
            .json(&body)
            .timeout(Duration::from_secs(300))
            .send()
            .context("POST /message")?;
        let status = resp.status().as_u16();
        let body = resp.text().context("reading the /message body")?;
        ensure!((200..300).contains(&status), "channel-http returned {status}: {body}");
        parse_sse_events(&body).into_iter().find(|e| e["done"] == true).ok_or_else(|| anyhow!("no done event: {body}"))
    }

    /// The model asks for `kubeclaw/read_attachment` on `handle` (`CALL_TOOL:`); fake-llm's reply carries the tool result.
    /// The model reply text. Errors name the whole final event so a refused turn is visible.
    fn read(&self, conversation: &str, handle: &str, text: bool) -> Result<String> {
        let args = if text { json!({"handle": handle, "text": true}) } else { json!({"handle": handle}) };
        let done = self.say(conversation, &format!("CALL_TOOL:kubeclaw/read_attachment:{args}"), None)?;
        let reply = text_of(&done).to_string();
        ensure!(!reply.is_empty(), "the turn's final event carried no text (a refusal?): {done}");
        Ok(reply)
    }
}

fn text_of(done: &Value) -> &str {
    done["text"].as_str().unwrap_or_default()
}

/// The last `n` characters of `s` (a char boundary, unlike a byte slice: the marker holds U+2026).
fn tail(s: &str, n: usize) -> &str {
    let start = s.char_indices().rev().nth(n).map(|(i, _)| i).unwrap_or(0);
    &s[start..]
}

fn set_echo_config(cfg: &Value) -> Result<()> {
    psql_scalar(&format!("UPDATE capability_manifest SET hook_config = '{cfg}'::jsonb WHERE name = 'echo'")).map(|_| ())
}

fn retained_rows(conv: &str) -> Result<String> {
    psql_scalar(&format!(
        "SELECT count(*) FROM message_attachment ma JOIN message m ON m.id = ma.message_id JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv}' AND ma.retained IS NOT NULL"
    ))
}

#[test]
fn a_large_pdf_retained_on_turn_one_is_readable_on_turn_two() -> Result<()> {
    let bytes = pdf_bytes();
    let handle = format!("att_{}", &sha_hex(&bytes)[..12]);
    let s = Suite::start(&[ON_ATT], json!({ON_ATT: {"by_handle": true, "retain": true, "mime": ["application/pdf"]}}))?;
    let conv = unique("rat-large");
    let done = s.say(&conv, "here is the report", Some(("application/pdf", "retain-me", &bytes)))?;
    ensure!(retained_rows(&conv)?.trim() == "1", "the text was stored with the binding; the turn ended with {done}");
    let reply = s.read(&conv, &handle, false)?;
    // where read_attachment_refuses_a_large_handle_by_size sees `attachment_too_large_to_read` without the opt-in
    ensure!(reply.contains("retained_text") && reply.contains("too_large"), "a retained_text result for a large item: {reply}");
    ensure!(reply.contains(&format!("retained retain-me {PDF_LEN}")), "the echo's text, with the descriptor's size: {reply}");
    ensure!(!reply.contains("attachment_too_large_to_read"), "not the size refusal: {reply}");
    Ok(())
}

#[test]
fn retain_big_is_truncated_with_the_marker() -> Result<()> {
    // an inline text/plain document (a few bytes, far below 5 MiB); a document reaches a hook only through an explicit `mime` entry
    let s = Suite::start(&[ON_ATT], json!({ON_ATT: {"mime": ["text/plain"], "retain": true}}))?;
    let conv = unique("rat-big");
    let body: &[u8] = b"hello retain-big";
    s.say(&conv, "here is a note", Some(("text/plain", "retain-big", body)))?;
    let handle = format!("att_{}", &sha_hex(body)[..12]);
    let reply = s.read(&conv, &handle, true)?;
    // fake-llm replies `tool result received: <JSON>`, so the marker arrives inside a JSON string: its newline is escaped. The e2e coordinator
    // uses the default 200000-token window, so the 24 000-character result is not elided by render; the reply is the live tool result anyway.
    ensure!(reply.contains("[… 16000 chars not retained …]"), "the marker with the exact count: ...{}", tail(&reply, 300));
    ensure!(reply.contains("\\n[… 16000 chars not retained …]"), "the marker's newline is escaped inside the JSON string");
    let after_original = reply.split("original").nth(1).unwrap_or_default();
    ensure!(after_original.chars().take(24).collect::<String>().contains("available"), "original says available for a text: true read");
    ensure!(reply.contains(&"r".repeat(24_000)) && !reply.contains(&"r".repeat(24_001)), "exactly 24 000 retained characters");
    Ok(())
}

#[test]
fn an_unopted_capability_retains_nothing() -> Result<()> {
    let bytes = pdf_bytes();
    let handle = format!("att_{}", &sha_hex(&bytes)[..12]);
    // the same upload as the first test, without `retain`
    let s = Suite::start(&[ON_ATT], json!({ON_ATT: {"by_handle": true, "mime": ["application/pdf"]}}))?;
    let conv = unique("rat-unopted");
    let done = s.say(&conv, "here is the report", Some(("application/pdf", "retain-me", &bytes)))?;
    ensure!(retained_rows(&conv)?.trim() == "0", "nothing was stored without the opt-in; the turn ended with {done}");
    let reply = s.read(&conv, &handle, false)?;
    ensure!(reply.contains("attachment_too_large_to_read"), "the size refusal is unchanged: {reply}");
    Ok(())
}

#[test]
fn de_opting_the_capability_hides_the_text() -> Result<()> {
    let bytes = pdf_bytes();
    let handle = format!("att_{}", &sha_hex(&bytes)[..12]);
    let opted = json!({ON_ATT: {"by_handle": true, "retain": true, "mime": ["application/pdf"]}});
    let s = Suite::start(&[ON_ATT], opted.clone())?;
    let conv = unique("rat-deopt");
    s.say(&conv, "here is the report", Some(("application/pdf", "retain-me", &bytes)))?;
    ensure!(s.read(&conv, &handle, false)?.contains("retained_text"), "control: readable while opted in");
    // the operator removes `retain` (a manifest re-PUT is the same row change): the same read is refused again, the row is untouched
    set_echo_config(&json!({ON_ATT: {"by_handle": true, "mime": ["application/pdf"]}}))?;
    let refused = s.read(&conv, &handle, false)?;
    ensure!(refused.contains("attachment_too_large_to_read"), "hidden after de-opting: {refused}");
    ensure!(s.read(&conv, &handle, true)?.contains("no_retained_text"), "text: true says nothing was retained");
    ensure!(retained_rows(&conv)?.trim() == "1", "revocation deletes nothing");
    // and re-opting restores the reads
    set_echo_config(&opted)?;
    ensure!(s.read(&conv, &handle, false)?.contains("retained_text"), "re-opting restores the read");
    Ok(())
}

fn drop_probe() {
    if let Err(e) = psql_scalar("DELETE FROM capability_manifest WHERE name = 'rat_probe'") {
        eprintln!("retained_attachment_text: dropping rat_probe failed: {e:#}");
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
fn the_admin_put_accepts_retain_on_on_attachment_and_refuses_it_elsewhere_with_the_exact_text() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let _cleanup = ProbeCleanup; // also drops a probe left by a killed run
    drop_probe();
    let manifest = |hook: &str, cfg: Value| {
        json!({"name": "rat_probe", "image": format!("registry.example/rat_probe@sha256:{}", "0".repeat(64)), "endpoint": ECHO_ENDPOINT,
               "credentials": [], "hooks": [hook], "hook_config": {hook: cfg}})
    };
    let put = |m: &Value| -> Result<(bool, String, String)> {
        let file = std::env::temp_dir().join(format!("kubeclaw-e2e-rat-{}.json", std::process::id()));
        std::fs::write(&file, m.to_string())?;
        let r = run_admin_cli(&admin.binary, &admin.addr, &["registry", "put", "capability", "--file", file.to_str().unwrap(), "--token", &admin.token], None);
        let _ = std::fs::remove_file(&file);
        r
    };
    let (ok, _out, err) = put(&manifest("kubeclaw.on_turn_pre", json!({"retain": true})))?;
    ensure!(!ok, "retain on on_turn_pre must be refused");
    ensure!(
        err.contains("hook_config retain is only allowed on kubeclaw.on_attachment, not kubeclaw.on_turn_pre"),
        "the exact text: {err}"
    );
    let (ok, _out, err) = put(&manifest("kubeclaw.on_attachment", json!({"retain": true})))?;
    ensure!(ok, "retain on on_attachment is accepted: {err}");
    let stored = admin.json(&["registry", "get", "capability", "--name", "rat_probe"])?;
    ensure!(stored["hook_config"]["kubeclaw.on_attachment"]["retain"] == true, "round-trips: {stored}");
    Ok(())
}
