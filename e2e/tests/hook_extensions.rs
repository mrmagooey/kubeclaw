// e2e/tests/hook_extensions.rs
//
// Hook extensions (docs/specs/2026-10-23-v2-hook-extensions.md): capability-echo, registered through the real admin
// `registry put capability`, declares `kubeclaw.on_turn_reply` (triggers matched against the model's reply, which fake-llm builds
// as `echo: <user text>`: `reply-deny`, `reply-redact`, `reply-fail`, `reply-sleep`) and, for the metadata tests,
// `kubeclaw.on_turn_post` with `include_metadata` (echo reports the last recorded post arguments on the next `on_turn_pre`),
// and, with include_rich, its triggers over the turn's attachments and links (docs/specs/2026-11-10-v2-reply-guard-rich.md).
// Asserts: a covered turn streams no chunk frame, the exact delivered texts, the database holds the delivered text and not the
// original, the `guard:echo` audit rows, the metadata shape (no text), a scheduled covered turn, and a `denied` tool outcome.
//
// Every test uses its own conversation (echo records `on_turn_post` per conversation, and a reply that quoted an earlier
// trigger would trigger again). Requires a cluster from `cd e2e && ./cluster-up.sh` with the coordinator and capability-echo
// images rebuilt from this branch, and must run with `--test-threads=1`.
mod support;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const ADMIN_PASSWORD: &str = "correct-horse-battery-hx-e2e";
const REPLY: &str = "kubeclaw.on_turn_reply";
const PRE: &str = "kubeclaw.on_turn_pre";
const POST: &str = "kubeclaw.on_turn_post";
const USER: &str = "e2e-user";
/// One turn whose tool calls produce a user-audience image AND a link (echo's `rich` tool, fake-llm's parallel directive).
const IMAGE_AND_LINK: &str =
    r#"CALL_TOOLS:[{"name":"echo__rich","input":{"kind":"user_png"}},{"name":"echo__rich","input":{"kind":"link"}}]"#;
/// One turn whose single tool call produces a user-audience image.
const IMAGE_ONLY: &str = r#"CALL_TOOL:echo__rich:{"kind":"user_png"}"#;

fn temp_file(name: &str, contents: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("kubeclaw-e2e-hx-{name}-{}", std::process::id()));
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

/// `kubeclaw-admin <args> --token <token>` with `--file <body>`; the temp file is removed afterwards.
fn admin_put(admin: &AdminSession, args: &[&str], body: &Value) -> Result<()> {
    let file = temp_file("body", &body.to_string());
    let mut full: Vec<&str> = args.to_vec();
    full.extend(["--file", file.to_str().unwrap(), "--token", &admin.token]);
    let result = run_admin_cli(&admin.binary, &admin.addr, &full, None);
    let _ = std::fs::remove_file(&file);
    let (ok, _out, stderr) = result?;
    if !ok {
        bail!("kubeclaw-admin {args:?} failed: {stderr}");
    }
    Ok(())
}

/// On drop, puts the shared `echo` registration back as it was before this file touched it.
struct RestoreEcho<'a> {
    admin: &'a AdminSession,
    /// `Some(None)` = confirmed absent (delete on drop); `Some(Some(m))` = put `m` back; `None` = the snapshot failed, so
    /// restore nothing rather than delete a registration that may exist.
    original: Option<Option<Value>>,
}
impl<'a> RestoreEcho<'a> {
    fn snapshot(admin: &'a AdminSession) -> Self {
        let original = match admin.json(&["registry", "get", "capability", "--name", "echo"]) {
            Ok(mut v) => {
                if let Some(o) = v.as_object_mut() {
                    o.remove("health"); // served, not part of the manifest
                }
                Some(Some(v))
            }
            Err(e) if format!("{e:#}").contains("not found:") => Some(None),
            Err(e) => {
                eprintln!("RestoreEcho: snapshot of echo's registration failed, it will not be restored: {e:#}");
                None
            }
        };
        RestoreEcho { admin, original }
    }
}
impl Drop for RestoreEcho<'_> {
    fn drop(&mut self) {
        let result = match &self.original {
            None => return,
            Some(Some(m)) => admin_put(self.admin, &["registry", "put", "capability"], m),
            Some(None) => run_admin_cli(
                &self.admin.binary,
                &self.admin.addr,
                &[
                    "registry",
                    "delete",
                    "capability",
                    "--name",
                    "echo",
                    "--token",
                    &self.admin.token,
                ],
                None,
            )
            .map(|_| ()),
        };
        if let Err(e) = result {
            eprintln!("RestoreEcho: restoring echo's registration failed: {e:#}");
        }
    }
}

/// On drop (also on panic or a failed wait), deletes the schedules (and their invoke roles) this test created in `conv`, so a
/// leftover one-shot cannot fire during a later test.
struct SweepSchedules(String);
impl Drop for SweepSchedules {
    fn drop(&mut self) {
        let matching = format!(
            "SELECT id FROM schedule WHERE conversation_ref = '{}'",
            self.0
        );
        for sql in [
            format!(
                "DELETE FROM role WHERE EXISTS (SELECT 1 FROM ({matching}) m WHERE role.name LIKE 'schedule-invoke-' || m.id::text || '-%')"
            ),
            format!("DELETE FROM schedule WHERE conversation_ref = '{}'", self.0),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("SweepSchedules failed ({sql}): {e:#}");
            }
        }
    }
}

fn echo_ready() -> Result<()> {
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    Ok(())
}

fn echo_manifest(hooks: &[&str], hook_config: Value) -> Value {
    json!({"name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"), "endpoint": ECHO_ENDPOINT,
           "credentials": [], "hooks": hooks, "hook_config": hook_config})
}

/// Removes a temp file on drop (the credential file must outlive the adapter's requests, so it cannot be removed at start).
struct RemoveFile(std::path::PathBuf);
impl Drop for RemoveFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn start_adapter(
    instance: &str,
    credential: &str,
) -> Result<(ChannelHttpProcess, PortForward, RemoveFile)> {
    let credential_file = temp_file(&format!("{instance}-credential"), credential);
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &channel_http_binary()?,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        instance,
        &credential_file,
    )?;
    // Kept: channel-http reads the credential file per request, not once at start.
    Ok((adapter, coord_pf, RemoveFile(credential_file)))
}

/// Seeds an instance + user (with `grants`), registers echo through the real admin validation path, starts channel-http.
fn register(
    admin: &AdminSession,
    tag: &str,
    grants: &[&str],
    hooks: &[&str],
    cfg: Value,
) -> Result<(ChannelHttpProcess, PortForward, RemoveFile)> {
    let instance = format!("http-e2e-hx-{tag}");
    let credential = seed_e2e_fixture_with_capability(
        &instance,
        &format!("hx-{tag}-user"),
        grants,
        &[("echo", ECHO_ENDPOINT, hooks)],
    )?;
    admin_put(
        admin,
        &["registry", "put", "capability"],
        &echo_manifest(hooks, cfg),
    )?;
    start_adapter(&instance, &credential)
}

/// One `/message` turn: the parsed SSE events (chunk frames included).
fn sse(adapter: &ChannelHttpProcess, conv: &str, text: &str) -> Result<Vec<Value>> {
    let (status, body) = adapter.say_raw(USER, conv, text, &unique("k"))?;
    ensure!(status == 200, "POST /message returned {status}: {body}");
    Ok(parse_sse_events(&body))
}
/// A covered turn's stream is exactly one frame, the final `done` event: no `{"delta": ..}` chunk frame.
fn only_done(events: &[Value]) -> bool {
    events.len() == 1 && events[0]["done"] == true && events[0].get("delta").is_none()
}

fn audit_high_water() -> Result<i64> {
    psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .parse()
        .context("max(authz_audit.id)")
}
fn audit_count(hw: i64, reason: &str, verdict: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource = 'guard:echo' AND reason = '{reason}' \
         AND verdict = '{verdict}' AND verb = 'invoke'"
    ))?
    .parse()
    .context("audit count")
}
fn guard_audit_total(hw: i64) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource LIKE 'guard:%'"
    ))?
    .parse()
    .context("audit total")
}
fn rows_containing(conv: &str, role: &str, needle: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = '{role}' AND m.content::text LIKE '%{needle}%'"
    ))?
    .parse()
    .context("rows containing")
}

/// Covered turn: nothing streams, and each verdict delivers its exact text, rewrites history and audits.
#[test]
fn a_covered_turn_streams_nothing_and_each_verdict_delivers_its_exact_text() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("hx-admin-reply", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf, _cred) = register(
        &admin,
        "reply",
        &["capability:echo"],
        &[REPLY],
        json!({REPLY: {"budget_secs": 10}}),
    )?;

    // positive control for "streams nothing": with NO reply hook declared the very same path must stream chunk frames then done,
    // else `only_done` below would pass even if the stack never streamed.
    admin_put(
        &admin,
        &["registry", "put", "capability"],
        &echo_manifest(&[], json!({})),
    )?;
    let events = sse(&adapter, &unique("hx-uncovered"), "hello uncovered")?;
    ensure!(
        events.iter().any(|e| e.get("delta").is_some())
            && events.last().is_some_and(|e| e["done"] == true),
        "an uncovered turn must stream at least one delta frame before done: {events:?}"
    );
    admin_put(
        &admin,
        &["registry", "put", "capability"],
        &echo_manifest(&[REPLY], json!({REPLY: {"budget_secs": 10}})),
    )?;

    // control: a plain reply passes; still one frame, nothing audited
    let hw = audit_high_water()?;
    let events = sse(&adapter, &unique("hx-pass"), "hello there")?;
    ensure!(
        only_done(&events),
        "a covered turn must stream no chunk frame: {events:?}"
    );
    ensure!(
        events[0]["text"]
            .as_str()
            .is_some_and(|t| t.contains("hello there")),
        "{events:?}"
    );
    ensure!(guard_audit_total(hw)? == 0, "pass writes nothing");

    // deny with echo's message
    let (hw, conv) = (audit_high_water()?, unique("hx-deny"));
    let events = sse(&adapter, &conv, "please reply-deny this")?;
    ensure!(only_done(&events), "{events:?}");
    ensure!(
        events[0]["text"] == "echo: the echo guard declined this reply",
        "{events:?}"
    );
    // channel-http carries turn errors in `text` (there is no `error` field), so the exact-text check above is
    // what proves this is a completed turn rather than a turn error.
    ensure!(
        rows_containing(&conv, "assistant", "reply-deny")? == 0,
        "the original reply is not in history"
    );
    ensure!(
        rows_containing(&conv, "assistant", "declined this reply")? == 1,
        "history holds what the user saw"
    );
    ensure!(audit_count(hw, "reply_denied", "deny")? == 1);

    // redact
    let (hw, conv) = (audit_high_water()?, unique("hx-redact"));
    let events = sse(&adapter, &conv, "please reply-redact this")?;
    ensure!(
        only_done(&events) && events[0]["text"] == "[redacted by echo]",
        "{events:?}"
    );
    ensure!(rows_containing(&conv, "assistant", "reply-redact")? == 0);
    ensure!(rows_containing(&conv, "assistant", "[redacted by echo]")? == 1);
    ensure!(audit_count(hw, "reply_replaced", "allow")? == 1);

    // closed failure (isError, no verdict)
    let (hw, conv) = (audit_high_water()?, unique("hx-fail"));
    let events = sse(&adapter, &conv, "please reply-fail now")?;
    ensure!(
        only_done(&events) && events[0]["text"] == "reply withheld: guard echo unavailable",
        "{events:?}"
    );
    ensure!(rows_containing(&conv, "assistant", "reply-fail")? == 0);
    ensure!(audit_count(hw, "reply_guard_failed", "deny")? == 1);

    // timeout past a 1 s budget (echo sleeps 3 s): a closed failure
    admin_put(
        &admin,
        &["registry", "put", "capability"],
        &echo_manifest(&[REPLY], json!({REPLY: {"budget_secs": 1}})),
    )?;
    let (hw, conv) = (audit_high_water()?, unique("hx-sleep"));
    let events = sse(&adapter, &conv, "please reply-sleep now")?;
    ensure!(
        only_done(&events) && events[0]["text"] == "reply withheld: guard echo unavailable",
        "{events:?}"
    );
    ensure!(audit_count(hw, "reply_guard_failed", "deny")? == 1);

    // on_error open: the same failure delivers the ORIGINAL reply (still unstreamed)
    admin_put(
        &admin,
        &["registry", "put", "capability"],
        &echo_manifest(
            &[REPLY],
            json!({REPLY: {"on_error": "open", "budget_secs": 10}}),
        ),
    )?;
    let (hw, conv) = (audit_high_water()?, unique("hx-open"));
    let events = sse(&adapter, &conv, "please reply-fail now")?;
    ensure!(only_done(&events), "still covered: {events:?}");
    ensure!(
        events[0]["text"]
            .as_str()
            .is_some_and(|t| t.contains("reply-fail")),
        "the original is delivered: {events:?}"
    );
    ensure!(
        guard_audit_total(hw)? == 0,
        "an open Failure writes no audit row"
    );
    Ok(())
}

/// `echo`'s `last on_turn_post args:` report out of a reply.
fn post_report(reply: &str) -> Option<Value> {
    const PREFIX: &str = "last on_turn_post args: ";
    let at = reply.find(PREFIX)?;
    serde_json::Deserializer::from_str(&reply[at + PREFIX.len()..])
        .into_iter::<Value>()
        .next()?
        .ok()
}
fn is_post_line(l: &str) -> bool {
    l.contains("capability-echo handled request") && l.contains("on_turn_post")
}
/// Sends turns and waits after each for echo to have handled that turn's `on_turn_post` (it runs after the reply is sent).
struct Turns<'a> {
    adapter: &'a ChannelHttpProcess,
    posts_seen: usize,
}
impl<'a> Turns<'a> {
    fn new(adapter: &'a ChannelHttpProcess) -> Result<Self> {
        Ok(Turns {
            adapter,
            posts_seen: count_matching_log_lines("capability-echo", is_post_line)?,
        })
    }
    fn say_settled(&mut self, conv: &str, text: &str) -> Result<String> {
        let reply = self.adapter.say(USER, conv, text, &unique("k"))?;
        wait_for_a_new_matching_log_line(
            "capability-echo",
            self.posts_seen,
            is_post_line,
            Duration::from_secs(30),
        )?;
        self.posts_seen = count_matching_log_lines("capability-echo", is_post_line)?;
        Ok(reply)
    }
    /// Settled turns until a reply carries a report accepted by `ok` (the first normally does).
    fn report(&mut self, conv: &str, ok: impl Fn(&Value) -> bool) -> Result<Value> {
        for n in 1..=5 {
            let reply = self.say_settled(conv, &format!("poll {n}"))?;
            if let Some(v) = post_report(&reply).filter(|v| ok(v)) {
                return Ok(v);
            }
        }
        Err(anyhow!(
            "no matching `last on_turn_post args:` report after 5 settled turns"
        ))
    }
}

/// `include_metadata`: the next `on_turn_pre` report shows `tools` and `usage` and no `text`/`reply`; without it, the base keys.
#[test]
fn on_turn_post_metadata_reaches_the_next_report_without_any_text() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("hx-admin-meta", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf, _cred) = register(
        &admin,
        "meta",
        &["capability:echo"],
        &[PRE, POST],
        json!({POST: {"include_metadata": true}}),
    )?;
    let mut turns = Turns::new(&adapter)?;
    let conv = unique("hx-meta");
    let first = turns.say_settled(&conv, "CALL_TOOL:echo__echo:{\"text\":\"secret-arg-text\"}")?;
    ensure!(
        first.contains("secret-arg-text (verified principal"),
        "positive control: the tool ran: {first}"
    );
    let report = turns.report(&conv, |v| {
        v["tools"].as_array().is_some_and(|t| !t.is_empty())
    })?;
    let t0 = &report["tools"][0];
    ensure!(
        t0["name"] == "echo__echo" && t0["source"] == "capability" && t0["outcome"] == "ok",
        "{report}"
    );
    ensure!(t0["duration_ms"].is_u64(), "{report}");
    ensure!(
        report["usage"]["model_calls"]
            .as_u64()
            .is_some_and(|n| n >= 2),
        "a tool round is two model calls: {report}"
    );
    ensure!(
        report["usage"]["input_tokens"].is_u64(),
        "fake-llm reports input tokens: {report}"
    );
    ensure!(
        report["usage"]["output_tokens"]
            .as_u64()
            .is_some_and(|n| n >= 1),
        "fake-llm reports output tokens: {report}"
    );
    ensure!(
        report.get("text").is_none() && report.get("reply").is_none(),
        "metadata is not text: {report}"
    );
    ensure!(
        !report.to_string().contains("secret-arg-text"),
        "tool arguments never appear: {report}"
    );

    // without the opt-in: exactly the two base keys
    admin_put(
        &admin,
        &["registry", "put", "capability"],
        &echo_manifest(&[PRE, POST], json!({})),
    )?;
    let conv2 = unique("hx-meta-off");
    turns.say_settled(&conv2, "first words")?;
    let base = turns.report(&conv2, |_| true)?;
    let mut keys: Vec<&str> = base
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    ensure!(keys == ["outcome", "turn_kind"], "{base}");
    Ok(())
}

/// A scheduled turn is covered: the vetted End reaches the channel (read back from /unsolicited) and the database.
#[test]
fn a_scheduled_covered_turn_delivers_only_the_vetted_text() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("hx-admin-sched", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf, _cred) = register(
        &admin,
        "sched",
        &["capability:echo", "tool:kubeclaw/schedule_turn"],
        &[REPLY],
        json!({REPLY: {"budget_secs": 10}}),
    )?;
    // Create the schedule WITHOUT the reply hook: the creating turn's own reply may quote the payload, and the trigger text must
    // only fire for the scheduled turn. The hook is declared again before the schedule fires (35 s away).
    admin_put(
        &admin,
        &["registry", "put", "capability"],
        &echo_manifest(&[], json!({})),
    )?;
    let conv = unique("hx-sched");
    let _sweep = SweepSchedules(conv.clone());
    let fire_at = chrono::Utc::now() + chrono::Duration::seconds(35);
    let args = json!({"payload": "scheduled reply-redact please", "at": fire_at.to_rfc3339()});
    let created = adapter.say(
        USER,
        &conv,
        &format!("CALL_TOOL:kubeclaw/schedule_turn:{args}"),
        &unique("k"),
    )?;
    ensure!(
        created.contains("schedule_id"),
        "schedule_turn did not create a schedule: {created:?}"
    );
    admin_put(
        &admin,
        &["registry", "put", "capability"],
        &echo_manifest(&[REPLY], json!({REPLY: {"budget_secs": 10}})),
    )?;
    wait_until(
        "the vetted End of the scheduled turn",
        Duration::from_secs(120),
        Duration::from_secs(3),
        || {
            Ok(adapter
                .unsolicited()?
                .iter()
                .find(|e| e["text"] == "[redacted by echo]")
                .cloned())
        },
        || {
            adapter
                .unsolicited()
                .map(|v| Value::Array(v).to_string())
                .unwrap_or_default()
        },
    )?;
    ensure!(
        rows_containing(&conv, "assistant", "[redacted by echo]")? == 1,
        "history holds the vetted text"
    );
    // The original scheduled reply is fake-llm's `echo: <payload>`. The bare trigger word cannot be the needle: the creating
    // turn's assistant tool_use row legitimately carries the payload as the tool's input.
    ensure!(
        rows_containing(&conv, "assistant", "echo: scheduled reply-redact")? == 0,
        "and not the original scheduled reply"
    );
    Ok(())
}

/// `denied`: a gated tool in a scheduled turn is refused `no_user` (an approval-gate refusal, no interactive round trip needed).
#[test]
fn a_tool_refused_by_the_approval_gate_is_reported_as_denied() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("hx-admin-denied", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let mut manifest = echo_manifest(&[PRE, POST], json!({POST: {"include_metadata": true}}));
    manifest["approval_tools"] = json!(["echo"]);
    let instance = "http-e2e-hx-denied";
    let credential = seed_e2e_fixture_with_capability(
        instance,
        "hx-denied-user",
        &["capability:echo", "tool:kubeclaw/schedule_turn"],
        &[("echo", ECHO_ENDPOINT, &[PRE, POST])],
    )?;
    admin_put(&admin, &["registry", "put", "capability"], &manifest)?;
    let (adapter, _pf, _cred) = start_adapter(instance, &credential)?;
    let conv = unique("hx-denied");
    let _sweep = SweepSchedules(conv.clone());
    // Two on_turn_post calls are expected for this conversation: the turn that creates the schedule, then the scheduled turn. The
    // polling turns below must not start before BOTH were recorded, or a poll's own post could overwrite the report unread.
    let posts_before = count_matching_log_lines("capability-echo", is_post_line)?;
    let fire_at = chrono::Utc::now() + chrono::Duration::seconds(10);
    let args =
        json!({"payload": "CALL_TOOL:echo__echo:{\"text\":\"x\"}", "at": fire_at.to_rfc3339()});
    let created = adapter.say(
        USER,
        &conv,
        &format!("CALL_TOOL:kubeclaw/schedule_turn:{args}"),
        &unique("k"),
    )?;
    ensure!(created.contains("schedule_id"), "{created:?}");
    wait_until(
        "the scheduled turn's refused call",
        Duration::from_secs(120),
        Duration::from_secs(3),
        || {
            Ok(
                (rows_containing(&conv, "tool", "no user is present to approve it")? > 0)
                    .then_some(()),
            )
        },
        || "(no tool row with the no_user text yet)".to_string(),
    )?;
    wait_until(
        "echo to have handled both on_turn_post calls",
        Duration::from_secs(60),
        Duration::from_secs(1),
        || {
            Ok(
                (count_matching_log_lines("capability-echo", is_post_line)? >= posts_before + 2)
                    .then_some(()),
            )
        },
        || "(fewer than two new on_turn_post lines)".to_string(),
    )?;
    let mut turns = Turns::new(&adapter)?;
    let report = turns.report(&conv, |v| {
        v["tools"].as_array().is_some_and(|t| !t.is_empty())
    })?;
    ensure!(
        report["tools"][0]["name"] == "echo__echo" && report["tools"][0]["outcome"] == "denied",
        "an approval-gate refusal is `denied`: {report}"
    );
    Ok(())
}

fn attachment_links(conv: &str) -> Result<String> {
    psql_scalar(&format!(
        "SELECT count(*) FROM message_attachment ma JOIN message m ON m.id = ma.message_id \
         JOIN conversation c ON c.id = m.conversation_id WHERE c.conversation_ref = '{conv}'"
    ))
}

fn rich_counts(done: &Value) -> (usize, usize) {
    (
        done["attachments"].as_array().map_or(0, Vec::len),
        done["consulted_links"].as_array().map_or(0, Vec::len),
    )
}

/// An opted-in guard sees the link and drops the rich output: the text is delivered, the attachment and link are not, and the attachment is
/// never stored. Positive control: the same guard without include_rich delivers both.
#[test]
fn an_include_rich_guard_sees_the_link_and_drop_rich_delivers_the_text_without_rich() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("hx-admin-rich-drop", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf, _cred) = register(&admin, "richdrop", &["capability:echo"], &[REPLY], json!({REPLY: {"budget_secs": 10}}))?;

    // control: a reply guard that did not opt in leaves the image and the link in place, unreviewed
    let (hw, ctl) = (audit_high_water()?, unique("hx-rich-ctl"));
    let events = sse(&adapter, &ctl, IMAGE_AND_LINK)?;
    ensure!(only_done(&events), "{events:?}");
    ensure!(rich_counts(&events[0]) == (1, 1), "both are delivered without include_rich: {events:?}");
    ensure!(events[0]["consulted_links"][0]["uri"] == "https://example.com/source", "{events:?}");
    ensure!(guard_audit_total(hw)? == 0, "a pass writes nothing: {events:?}");
    ensure!(attachment_links(&ctl)? == "1", "control: the delivered attachment is stored and linked: {events:?}");
    let control_text = events[0]["text"].as_str().unwrap_or("").to_string();
    ensure!(!control_text.is_empty(), "control: the model's text: {events:?}");

    // opted in: echo sees the link, answers drop_rich
    admin_put(
        &admin,
        &["registry", "put", "capability"],
        &echo_manifest(&[REPLY], json!({REPLY: {"budget_secs": 10, "include_rich": true}})),
    )?;
    let (hw, conv) = (audit_high_water()?, unique("hx-rich-drop"));
    let events = sse(&adapter, &conv, IMAGE_AND_LINK)?;
    ensure!(only_done(&events), "{events:?}");
    ensure!(
        events[0]["text"].as_str() == Some(control_text.as_str()),
        "the model's own text is delivered unchanged (equal to the control turn's): {events:?}"
    );
    ensure!(rich_counts(&events[0]) == (0, 0), "no attachment and no link: {events:?}");
    ensure!(attachment_links(&conv)? == "0", "the staged attachment was never stored: {events:?}");
    ensure!(audit_count(hw, "reply_rich_dropped", "allow")? == 1, "one allow row: {events:?}");
    ensure!(guard_audit_total(hw)? == 1, "and nothing else: {events:?}");
    Ok(())
}

/// An opted-in guard receives the image's bytes (echo compares them with its own PNG) and denies it; the user gets the deny text and no
/// attachment. Positive control: without include_rich the same turn delivers the attachment.
#[test]
fn an_include_rich_guard_sees_the_image_bytes_and_denies_while_a_guard_without_include_rich_delivers_it() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("hx-admin-rich-deny", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf, _cred) = register(
        &admin,
        "richdeny",
        &["capability:echo"],
        &[REPLY],
        json!({REPLY: {"budget_secs": 10, "include_rich": true}}),
    )?;
    let (hw, conv) = (audit_high_water()?, unique("hx-rich-deny"));
    let events = sse(&adapter, &conv, IMAGE_ONLY)?;
    ensure!(only_done(&events), "{events:?}");
    ensure!(
        events[0]["text"] == "echo: the echo guard declined this attachment",
        "the guard saw the bytes and denied: {events:?}"
    );
    ensure!(rich_counts(&events[0]) == (0, 0), "{events:?}");
    ensure!(attachment_links(&conv)? == "0", "a denied attachment is never stored: {events:?}");
    ensure!(audit_count(hw, "reply_denied", "deny")? == 1, "{events:?}");

    // control: the same turn with a guard that did not opt in delivers the image
    admin_put(
        &admin,
        &["registry", "put", "capability"],
        &echo_manifest(&[REPLY], json!({REPLY: {"budget_secs": 10}})),
    )?;
    let (hw, conv) = (audit_high_water()?, unique("hx-rich-pass"));
    let events = sse(&adapter, &conv, IMAGE_ONLY)?;
    ensure!(only_done(&events), "{events:?}");
    ensure!(rich_counts(&events[0]) == (1, 0), "the image is delivered: {events:?}");
    ensure!(
        events[0]["text"].as_str().is_some_and(|t| t.contains("[user-facing attachment: image/png, 70 bytes]")),
        "{events:?}"
    );
    ensure!(attachment_links(&conv)? == "1", "{events:?}");
    ensure!(guard_audit_total(hw)? == 0, "{events:?}");
    Ok(())
}
