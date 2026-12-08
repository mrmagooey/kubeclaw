// e2e/tests/attachment_handles.rs
//
// Attachment handles end to end (docs/specs/2026-10-28-v2-attachment-handles.md section 6): channel-http posts a PDF in one turn;
// in a LATER turn (1) the reference capability `echo` and (2) the reference tool Job `tool-slow` fetch it by handle through the
// workload gateway (a second conversation's delegation gets 404 for the same handle), and (3) the model re-reads it with
// kubeclaw/read_attachment, which fake-llm sees as a `document` nested in the tool_result; a still-later turn has only the label.
// The vehicles exercise the interface only. Requires a cluster from `cd e2e && ./cluster-up.sh` with e2e/manifests/capability-echo.yaml
// applied and the tool-slow:e2e image; run with `--test-threads=1`.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::Engine;
use serde_json::json;
use sha2::{Digest, Sha256};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const CHANNEL: &str = "ah-http";
const USER: &str = "ah-user";
const NATIVE_USER: &str = "e2e-user";
const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const TOOL: &str = "fetchtool";
const TOOL_IMAGE: &str = "tool-slow:e2e";
const ADMIN: &str = "ah-admin";
const ADMIN_PW: &str = "ah-admin-password-1";
const PDF: &[u8] = b"%PDF-1.7 attachment handle e2e report body";

fn sha_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn handle_of(bytes: &[u8]) -> String {
    format!("att_{}", &sha_hex(bytes)[..12])
}

/// Removes the suite's conversations, audit rows and tool row, whatever the test did.
struct Restore;
impl Restore {
    fn sweep() {
        for sql in [
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM authz_audit WHERE resource LIKE 'attachment:{CHANNEL}:%'"),
            format!("DELETE FROM tool_manifest WHERE name = '{TOOL}'"),
            format!("DELETE FROM quota_bucket WHERE kind = 'attachment_fetch' AND principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
            // The shared `echo` capability was registered with uses.attachments; put back the seed default (other suites re-seed it).
            r#"UPDATE capability_manifest SET uses = '{"llm": false, "capabilities": []}' WHERE name = 'echo'"#.to_string(),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("attachment_handles cleanup failed ({sql}): {e:#}");
            }
        }
    }
}
impl Drop for Restore {
    fn drop(&mut self) {
        Restore::sweep();
    }
}

struct Suite {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
    _restore: Restore,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Suite {
    fn start() -> Result<Self> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        ensure_control_plane()?;
        let _ring = shared_ring();
        if wait_for_deployment("capability-echo", Duration::from_secs(90)) != RolloutOutcome::Ready {
            bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready (is e2e/manifests/capability-echo.yaml applied?)");
        }
        let restore = Restore;
        Restore::sweep();
        let register = format!("{TOOL}:{TOOL_IMAGE}:");
        let tool_uses = format!(r#"{TOOL}:{{"attachments":true}}"#);
        let credential = seed_e2e_fixture_with_capability_and(
            CHANNEL,
            USER,
            &["capability:echo", "tool:fetchtool", "tool:kubeclaw/read_attachment", "tool:kubeclaw/list_attachments"],
            &[("echo", CAPABILITY_ENDPOINT, &[])],
            &["--capability-uses", r#"echo:{"attachments":true}"#, "--register-tool", &register, "--tool-uses", &tool_uses],
        )?;
        let credential_file = write_temp_credential("attachment-handles", &credential);
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(
            &binary,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            CHANNEL,
            &credential_file,
        )?;
        Ok(Suite { adapter, _coord_pf: coord_pf, _restore: restore, _serial: serial })
    }

    /// One user message in `conversation`, optionally with one attachment; returns the `done` event's text.
    fn say(&self, conversation: &str, text: &str, attachment: Option<(&str, &[u8])>) -> Result<String> {
        let mut body = json!({
            "user": NATIVE_USER, "conversation": conversation, "text": text, "idempotency_key": unique("ah-key"),
        });
        if let Some((mime, bytes)) = attachment {
            body["attachments"] = json!([{"mime": mime, "data_base64": base64::engine::general_purpose::STANDARD.encode(bytes)}]);
        }
        let resp = reqwest::blocking::Client::new()
            .post(format!("http://{}/message", self.adapter.http_addr))
            .json(&body)
            .timeout(Duration::from_secs(150))
            .send()
            .context("POST /message")?;
        ensure!(resp.status().is_success(), "channel-http returned {}", resp.status());
        let text = resp.text()?;
        let events = parse_sse_events(&text);
        let done = events.iter().find(|e| e["done"] == true).ok_or_else(|| anyhow!("no done event: {text}"))?;
        Ok(done["text"].as_str().unwrap_or_default().to_string())
    }
}

#[test]
fn a_capability_and_a_tool_fetch_an_earlier_turns_attachment_by_handle_and_a_second_conversation_gets_404() -> Result<()> {
    let s = Suite::start()?;
    let (conv_a, conv_b) = (unique("ah-a"), unique("ah-b"));
    let (sha, handle) = (sha_hex(PDF), handle_of(PDF));
    // Turn 1: the upload. Positive control: the provider received the document natively.
    let r1 = s.say(&conv_a, "here is the report", Some(("application/pdf", PDF)))?;
    ensure!(r1.contains(&format!("saw document application/pdf {}", PDF.len())), "turn 1: {r1}");
    // Turn 2 (a LATER turn, no attachment): the reference capability fetches it by handle through the gateway.
    let args = json!({"handle": handle}).to_string();
    let r2 = s.say(&conv_a, &format!("CALL_TOOL:echo__fetch_attachment:{args}"), None)?;
    ensure!(r2.contains(&format!("fetched application/pdf {} sha256={sha}", PDF.len())), "capability fetch: {r2}");
    // Turn 3: the reference tool Job (uses.attachments => KUBECLAW_GATEWAY_URL + delegation) does the same.
    let targs = json!({"fetch_attachment": handle}).to_string();
    let r3 = s.say(&conv_a, &format!("CALL_TOOL:{TOOL}:{targs}"), None)?;
    let out = first_json_object(&r3)?;
    ensure!(
        out["attachment"] == json!({"status": 200, "mime": "application/pdf", "size": PDF.len(), "sha256": sha}),
        "tool fetch: {r3}"
    );
    // Another conversation's delegation: the same handle is a 404 for both (and no bytes or hash leak into the reply).
    let r4 = s.say(&conv_b, &format!("CALL_TOOL:echo__fetch_attachment:{args}"), None)?;
    ensure!(r4.contains("attachment_not_found") && !r4.contains(&sha), "foreign conversation (capability): {r4}");
    let r5 = s.say(&conv_b, &format!("CALL_TOOL:{TOOL}:{targs}"), None)?;
    let out = first_json_object(&r5)?;
    ensure!(out["attachment"] == json!({"status": 404, "error": "attachment_not_found"}), "foreign conversation (tool): {r5}");
    // Audit: two allow rows (capability, tool), two deny rows, scoped to this channel.
    let count = |verdict: &str, extra: &str| -> Result<String> {
        psql_scalar(&format!(
            "SELECT count(*) FROM authz_audit WHERE verb = 'read' AND verdict = '{verdict}' AND resource LIKE 'attachment:{CHANNEL}:%' {extra}"
        ))
        .map(|s| s.trim().to_string())
    };
    ensure!(count("allow", "")? == "2", "allow rows: {}", count("allow", "")?);
    let deny = count("deny", "AND reason = 'attachment_not_found'")?;
    ensure!(deny == "2", "deny rows: expected 2, saw {deny}");
    for via in ["capability:echo", "tool:fetchtool"] {
        let n = count("allow", &format!("AND via = '{via}'"))?;
        ensure!(n == "1", "allow row via {via}: expected 1, saw {n}");
    }
    let with_id = count("allow", "AND reason LIKE 'message_id=%'")?;
    ensure!(with_id == "2", "the sending message id is recorded: expected 2 rows, saw {with_id}");
    Ok(())
}

#[test]
fn read_attachment_nests_a_document_in_the_tool_result_and_a_later_turn_has_only_the_label() -> Result<()> {
    let s = Suite::start()?;
    let (conv_c, conv_d) = (unique("ah-c"), unique("ah-d"));
    let handle = handle_of(PDF);
    s.say(&conv_c, "here is the report", Some(("application/pdf", PDF)))?;
    // The model re-reads it in a later turn: fake-llm sees a `document` nested in the tool_result.
    let args = json!({"handle": handle}).to_string();
    let r2 = s.say(&conv_c, &format!("CALL_TOOL:kubeclaw/read_attachment:{args}"), None)?;
    ensure!(r2.contains(&format!("tool result document application/pdf {}", PDF.len())), "nested document: {r2}");
    ensure!(r2.contains(&format!("[attachment {handle}:")) && r2.contains("read in an earlier step"), "label text: {r2}");
    // A still-later turn: no document anywhere in the history, top level or nested. The in-turn r2 reply above (fake-llm named the
    // nested document) is the end-to-end positive control that nesting is observable at all; r4 below controls the counter itself.
    let r3 = s.say(&conv_c, "COUNT_MEDIA", None)?;
    ensure!(r3 == "media top_level_documents=0 nested_documents=0", "later turn: {r3}");
    // Positive control: the same counter DOES see a document that is really there.
    let r4 = s.say(&conv_d, "COUNT_MEDIA", Some(("application/pdf", PDF)))?;
    ensure!(r4 == "media top_level_documents=1 nested_documents=0", "control: {r4}");
    Ok(())
}

#[test]
fn list_attachments_names_the_handle_and_an_unknown_handle_is_an_error_text() -> Result<()> {
    let s = Suite::start()?;
    let conv = unique("ah-e");
    let handle = handle_of(PDF);
    s.say(&conv, "here is the report", Some(("application/pdf", PDF)))?;
    let listed = s.say(&conv, "CALL_TOOL:kubeclaw/list_attachments:{}", None)?;
    ensure!(listed.contains(&handle) && listed.contains("application/pdf"), "list: {listed}");
    let missing = s.say(&conv, r#"CALL_TOOL:kubeclaw/read_attachment:{"handle":"att_000000000000"}"#, None)?;
    ensure!(missing.contains("attachment_not_found"), "unknown handle: {missing}");
    // A fresh conversation lists nothing (positive control above: the same call lists the PDF here).
    let empty = s.say(&unique("ah-empty"), "CALL_TOOL:kubeclaw/list_attachments:{}", None)?;
    ensure!(empty.contains(r#"{"attachments":[]}"#), "empty list: {empty}");
    Ok(())
}

/// `kubeclaw-admin user <action> ah-user` (the CLI prints plain text, not JSON).
fn set_user(admin: &AdminSession, action: &str) -> Result<()> {
    let (ok, _out, err) = run_admin_cli(&admin.binary, &admin.addr, &["user", action, USER, "--token", &admin.token], None)?;
    ensure!(ok, "kubeclaw-admin user {action} {USER} failed: {err}");
    Ok(())
}

/// Re-enables the suite's user on drop, so a failed assertion cannot leave it disabled for later tests.
struct ReEnable<'a>(&'a AdminSession);
impl Drop for ReEnable<'_> {
    fn drop(&mut self) {
        if let Err(e) = set_user(self.0, "enable") {
            eprintln!("re-enabling {USER} failed: {e:#}");
        }
    }
}

#[test]
fn a_disabled_users_turn_token_is_refused_by_the_gateway() -> Result<()> {
    let s = Suite::start()?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let conv = unique("ah-dis");
    let (sha, handle) = (sha_hex(PDF), handle_of(PDF));
    s.say(&conv, "here is the report", Some(("application/pdf", PDF)))?;
    // Positive control: with the user active the same slow fetch through the tool Job's turn delegation succeeds.
    let args = json!({"seconds": 1, "fetch_attachment": handle}).to_string();
    let ok = first_json_object(&s.say(&conv, &format!("CALL_TOOL:{TOOL}:{args}"), None)?)?;
    ensure!(ok["attachment"] == json!({"status": 200, "mime": "application/pdf", "size": PDF.len(), "sha256": sha}), "control: {ok}");
    // The tool sleeps, THEN fetches with its turn delegation: disable the user once the Job's pod is running.
    let args = json!({"seconds": 20, "fetch_attachment": handle}).to_string();
    let _guard = ReEnable(&admin);
    let reply = std::thread::scope(|scope| -> Result<String> {
        let turn = scope.spawn(|| s.say(&conv, &format!("CALL_TOOL:{TOOL}:{args}"), None));
        let started = wait_until(
            "the tool Job's pod to run",
            Duration::from_secs(90),
            Duration::from_millis(500),
            || {
                let out = kubectl(&["-n", "kubeclaw-e2e", "get", "pods", "-l", &format!("kubeclaw.io/tool={TOOL}"), "-o", "jsonpath={.items[*].status.phase}"])?;
                Ok(out.split_whitespace().any(|p| p == "Running").then_some(()))
            },
            || "pods".to_string(),
        );
        let disabled = started.and_then(|()| set_user(&admin, "disable"));
        let reply = turn.join().map_err(|_| anyhow!("turn thread panicked"))?;
        disabled?;
        reply
    })?;
    let out = first_json_object(&reply)?;
    ensure!(out["attachment"] == json!({"status": 403, "error": "principal_disabled"}), "disabled user's fetch: {reply}");
    Ok(())
}
