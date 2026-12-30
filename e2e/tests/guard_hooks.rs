// e2e/tests/guard_hooks.rs
//
// Guard hooks (docs/specs/2026-10-22-v2-guard-hooks.md): capability-echo, registered through the real admin
// `registry put capability` with both `kubeclaw.on_turn_pre` and `kubeclaw.on_tool_result`, vetoes a message
// (`guard-deny`), fails (`guard-fail`, `on_error` closed/open), withholds / redacts / times out a tool result
// (`guard-withhold`, `guard-redact`, `guard-sleep` against a 1 s budget) or passes. Asserts the wire text, what is
// persisted (a vetoed message leaves no row; a withheld result is never in history) and the `guard:echo` audit rows.
//
// The tool-call guard (`kubeclaw.on_tool_call`, docs/specs/2026-10-30-v2-tool-call-guard.md) is exercised through a real
// `echo__echo` tool call: deny, rewrite, schema-invalid rewrite, failure, timeout (closed/open) and pass, with the wire
// text, what echo was dialled with, history and the `guard:echo` audit rows asserted.
//
// The capability is registered as `echo`, so every wire text reads `echo: ...` / `... by echo`. The task-path
// (`on_tool_result` on a background-task result) is covered by integration tests only; there is no task e2e.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with the coordinator and capability-echo images rebuilt from this
// branch, and must run with `--test-threads=1`.
mod support;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

use sha2::{Digest, Sha256};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use support::*;

const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const ADMIN_PASSWORD: &str = "correct-horse-battery-gh-e2e";
const PRE: &str = "kubeclaw.on_turn_pre";
const RES: &str = "kubeclaw.on_tool_result";
const CALL: &str = "kubeclaw.on_tool_call";
const USER: &str = "e2e-user";

fn temp_file(name: &str, contents: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("kubeclaw-e2e-gh-{name}-{}", std::process::id()));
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
    /// `Some(None)` = confirmed absent (delete on drop); `Some(Some(m))` = put `m` back; `None` = the snapshot
    /// failed, so restore nothing rather than delete a registration that may exist.
    original: Option<Option<Value>>,
    /// Also delete the `echo_peer` registration on drop (the peer pair test).
    peer: bool,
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
            // The admin CLI prefixes a 404 with "not found:"; only that proves echo is absent.
            Err(e) if format!("{e:#}").contains("not found:") => Some(None),
            Err(e) => {
                eprintln!("RestoreEcho: snapshot of echo's registration failed, it will not be restored: {e:#}");
                None
            }
        };
        RestoreEcho { admin, original, peer: false }
    }

    /// Marks that this test also registers `echo_peer`, which is deleted on drop.
    fn with_peer(mut self) -> Self {
        self.peer = true;
        self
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
                &["registry", "delete", "capability", "--name", "echo", "--token", &self.admin.token],
                None,
            )
            .map(|_| ()),
        };
        if let Err(e) = result {
            eprintln!("RestoreEcho: restoring echo's registration failed: {e:#}");
        }
        if self.peer {
            let gone = run_admin_cli(
                &self.admin.binary,
                &self.admin.addr,
                &["registry", "delete", "capability", "--name", "echo_peer", "--token", &self.admin.token],
                None,
            );
            if let Err(e) = gone {
                eprintln!("RestoreEcho: deleting echo_peer failed: {e:#}");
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

/// The JSON object after echo's `on_turn_pre args: ` prefix in a turn's reply text.
fn hook_args(reply: &str) -> Value {
    const PREFIX: &str = "on_turn_pre args: ";
    let at = reply
        .find(PREFIX)
        .unwrap_or_else(|| panic!("no `{PREFIX}` block in the reply, so echo's hook did not run: {reply}"));
    serde_json::Deserializer::from_str(&reply[at + PREFIX.len()..])
        .into_iter::<Value>()
        .next()
        .unwrap_or_else(|| panic!("no JSON after the prefix: {reply}"))
        .unwrap_or_else(|e| panic!("unparsable args JSON ({e}): {reply}"))
}

/// channel-http renders a turn error into the done event's `text` as its Debug form:
/// `Error { code: "turn_error", message: "<wire text>" }`.
fn turn_error_text(done: &Value) -> Option<String> {
    let text = done["text"].as_str()?;
    if text.contains(r#"code: "turn_error""#) {
        // Extract the message between `message: "` and the closing `"`
        const PREFIX: &str = r#"message: ""#;
        if let Some(start) = text.find(PREFIX) {
            let start = start + PREFIX.len();
            if let Some(end) = text[start..].find('"') {
                return Some(text[start..start + end].to_string());
            }
        }
    }
    None
}

fn start_adapter(instance: &str, credential: &str) -> Result<(ChannelHttpProcess, PortForward)> {
    let credential_file = temp_file(&format!("{instance}-credential"), credential);
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &channel_http_binary()?,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        instance,
        &credential_file,
    )?;
    // Kept: channel-http reads the credential file per request, not once at start.
    Ok((adapter, coord_pf))
}

/// echo declaring both guard hooks, with the given `hook_config` (a PUT is a full replace).
fn echo_guard_manifest(hook_config: Value) -> Value {
    json!({"name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"), "endpoint": ECHO_ENDPOINT,
           "credentials": [], "hooks": [PRE, RES], "hook_config": hook_config})
}

/// Seeds an instance + user (with `grants`), registers echo through the real admin validation path, starts channel-http.
fn register(admin: &AdminSession, tag: &str, grants: &[&str], cfg: Value) -> Result<(ChannelHttpProcess, PortForward)> {
    let instance = format!("http-e2e-gh-{tag}");
    let credential = seed_e2e_fixture_with_capability(&instance, &format!("gh-{tag}-user"), grants, &[("echo", ECHO_ENDPOINT, &[PRE, RES])])?;
    admin_put(admin, &["registry", "put", "capability"], &echo_guard_manifest(cfg))?;
    start_adapter(&instance, &credential)
}

// Guard audit rows are written (awaited) inside the hook run, before the turn proceeds to its reply, so a count read
// right after the done event is stable (no polling needed).
fn audit_high_water() -> Result<i64> {
    psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?.parse().context("max(authz_audit.id)")
}
/// Rows after `hw` for resource `guard:echo` with this reason and verdict (verb invoke).
fn audit_count(hw: i64, reason: &str, verdict: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource = 'guard:echo' AND reason = '{reason}' \
         AND verdict = '{verdict}' AND verb = 'invoke'"
    ))?.parse().context("audit count")
}
fn guard_audit_total(hw: i64) -> Result<i64> {
    psql_scalar(&format!("SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource LIKE 'guard:%'"))?.parse().context("audit total")
}
fn user_rows(conv: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = 'user'"
    ))?.parse().context("user rows")
}
fn rows_containing(conv: &str, role: &str, needle: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = '{role}' AND m.content::text LIKE '%{needle}%'"
    ))?.parse().context("rows containing")
}

/// A vetoed message is neither stored nor visible to a later turn, and the retry is still the conversation's first turn.
#[test]
fn on_turn_pre_guard_vetoes_leaves_no_row_and_the_vetoed_text_never_reaches_a_later_turn() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("gh-admin-veto", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf) = register(&admin, "veto", &["capability:echo"], json!({PRE: {"include_text": true, "budget_secs": 10}}))?;
    let hw = audit_high_water()?;
    let conv = unique("gh-conv");

    let done = adapter.say_done(USER, &conv, "hello guard-deny secret", &unique("k"))?;
    assert_eq!(turn_error_text(&done).as_deref(), Some("echo: the echo guard declined this message"), "{done}");
    assert_eq!(user_rows(&conv)?, 0, "the vetoed message is not stored");
    assert_eq!(audit_count(hw, "turn_denied", "deny")?, 1);

    let reply = adapter.say(USER, &conv, "a perfectly fine message", &unique("k"))?;
    assert_eq!(hook_args(&reply)["first_turn"], json!(true), "nothing was stored, so the retry is the first turn: {reply}");
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
             WHERE c.conversation_ref = '{conv}' AND m.content::text LIKE '%guard-deny%'"
        ))?,
        "0",
        "the vetoed text is nowhere in the history"
    );
    Ok(())
}

/// `guard-fail` is a Failure: `on_error: "closed"` ends the turn, `"open"` lets it through.
#[test]
fn on_turn_pre_guard_fail_follows_on_error() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("gh-admin-fail", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf) = register(&admin, "fail", &["capability:echo"], json!({PRE: {"include_text": true, "on_error": "closed", "budget_secs": 10}}))?;
    let hw = audit_high_water()?;

    let conv = unique("gh-closed");
    let done = adapter.say_done(USER, &conv, "please guard-fail now", &unique("k"))?;
    assert_eq!(turn_error_text(&done).as_deref(), Some("echo: guard unavailable"), "{done}");
    assert_eq!(user_rows(&conv)?, 0);
    assert_eq!(audit_count(hw, "turn_guard_failed", "deny")?, 1);

    admin_put(&admin, &["registry", "put", "capability"], &echo_guard_manifest(json!({PRE: {"include_text": true, "on_error": "open", "budget_secs": 10}})))?;
    let conv = unique("gh-open");
    let hw2 = audit_high_water()?;
    let done = adapter.say_done(USER, &conv, "please guard-fail now", &unique("k"))?;
    assert!(turn_error_text(&done).is_none(), "an open guard that malfunctions lets the turn proceed: {done}");
    assert_eq!(user_rows(&conv)?, 1, "and the row is persisted as before");
    assert_eq!(guard_audit_total(hw2)?, 0, "an open Failure writes no audit row");
    Ok(())
}

/// withhold / redact / sleep (default closed, 1 s budget) / pass, each through a real `echo__echo` tool call.
#[test]
fn on_tool_result_guard_withholds_redacts_fails_closed_and_passes() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("gh-admin-result", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf) = register(&admin, "result", &["capability:echo"], json!({RES: {"include_content": true, "budget_secs": 10}}))?;
    let call = |t: &str| format!("CALL_TOOL:echo__echo:{{\"text\":\"{t}\"}}");

    let (conv, hw) = (unique("gh-w"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("guard-withhold"), &unique("k"))?;
    assert!(out.contains("tool result withheld by echo"), "the turn completes and the model saw the fixed text: {out}");
    assert_eq!(rows_containing(&conv, "tool", "guard-withhold")?, 0, "history holds the fixed text, not the result");
    assert_eq!(audit_count(hw, "result_denied", "deny")?, 1);

    let (conv, hw) = (unique("gh-r"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("guard-redact"), &unique("k"))?;
    assert!(out.contains("[redacted by echo]"), "{out}");
    assert_eq!(rows_containing(&conv, "tool", "[redacted by echo]")?, 1);
    assert_eq!(rows_containing(&conv, "tool", "guard-redact")?, 0);
    assert_eq!(audit_count(hw, "result_replaced", "allow")?, 1);

    // guard-fail: a closed Failure (isError, no verdict)
    let (conv, hw) = (unique("gh-f"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("guard-fail"), &unique("k"))?;
    assert!(out.contains("tool result withheld: guard echo unavailable"), "{out}");
    assert_eq!(audit_count(hw, "result_guard_failed", "deny")?, 1);

    // positive control: the guard is live, it just has nothing to say
    let (conv, hw) = (unique("gh-p"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("plain words"), &unique("k"))?;
    assert!(out.contains("plain words (verified principal"), "{out}");
    assert_eq!(guard_audit_total(hw)?, 0, "pass writes nothing");

    // Only the timeout case (last) gets the 1 s budget (the store minimum); echo sleeps 3 s.
    admin_put(
        &admin,
        &["registry", "put", "capability"],
        &echo_guard_manifest(json!({RES: {"include_content": true, "budget_secs": 1}})),
    )?;
    let (conv, hw) = (unique("gh-s"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("guard-sleep"), &unique("k"))?;
    assert!(out.contains("tool result withheld: guard echo unavailable"), "{out}");
    assert_eq!(audit_count(hw, "result_guard_failed", "deny")?, 1);
    Ok(())
}

/// A principal without `invoke capability:echo` is not guarded, even though echo declares the hooks.
#[test]
fn a_principal_without_the_grant_is_not_guarded() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("gh-admin-ungranted", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf) = register(&admin, "ungranted", &[], json!({PRE: {"include_text": true, "budget_secs": 10}}))?;
    let hw = audit_high_water()?;
    let conv = unique("gh-ung");
    let done = adapter.say_done(USER, &conv, "guard-deny please", &unique("k"))?;
    assert!(turn_error_text(&done).is_none(), "no grant, no guard: {done}");
    assert_eq!(user_rows(&conv)?, 1);
    assert_eq!(guard_audit_total(hw)?, 0);
    Ok(())
}

/// echo declaring only the tool-call guard, with the given `hook_config` (a PUT is a full replace).
fn echo_call_manifest(hook_config: Value) -> Value {
    json!({"name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"), "endpoint": ECHO_ENDPOINT,
           "credentials": [], "hooks": [CALL], "hook_config": hook_config})
}

/// Like `register`, for the tool-call guard.
fn register_call(admin: &AdminSession, tag: &str, grants: &[&str], cfg: Value) -> Result<(ChannelHttpProcess, PortForward)> {
    let instance = format!("http-e2e-gh-{tag}");
    let credential = seed_e2e_fixture_with_capability(&instance, &format!("gh-{tag}-user"), grants, &[("echo", ECHO_ENDPOINT, &[CALL])])?;
    admin_put(admin, &["registry", "put", "capability"], &echo_call_manifest(cfg))?;
    start_adapter(&instance, &credential)
}

/// echo's own result text for `echo__echo` contains `(verified principal`: its presence in history proves echo was DIALLED.
const DIALLED: &str = "(verified principal";

/// deny / rewrite / bad rewrite / fail / sleep / pass, each through a real `echo__echo` tool call.
#[test]
fn on_tool_call_guard_denies_rewrites_fails_closed_and_passes() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("gh-admin-call", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf) = register_call(&admin, "call", &["capability:echo"], json!({CALL: {"budget_secs": 10}}))?;
    let call = |t: &str| format!("CALL_TOOL:echo__echo:{{\"text\":\"{t}\"}}");

    // positive control first: the guard is live, it just has nothing to say, and echo IS dialled (so DIALLED is visible)
    let (conv, hw) = (unique("gh-cp"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("plain words"), &unique("k"))?;
    assert!(out.contains("plain words (verified principal"), "{out}");
    assert!(rows_containing(&conv, "tool", DIALLED)? >= 1, "the probe can see a dialled echo");
    assert_eq!(guard_audit_total(hw)?, 0, "pass writes nothing");

    // deny: the model sees the fixed text plus the guard's sanitised message, and echo is never dialled
    let (conv, hw) = (unique("gh-cd"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("guard-call-deny"), &unique("k"))?;
    assert!(out.contains("tool call refused by echo: the echo call guard declined this call"), "{out}");
    assert_eq!(rows_containing(&conv, "tool", DIALLED)?, 0, "echo was never dialled");
    assert_eq!(audit_count(hw, "call_denied", "deny")?, 1);

    // rewrite: the tool runs with the rewritten arguments, the result leads with the note, history keeps the original tool_use
    let (conv, hw) = (unique("gh-cr"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("say guard-call-rewrite now"), &unique("k"))?;
    assert!(out.contains("arguments were modified by guard echo"), "{out}");
    assert!(out.contains("say guard-call-rewritten now (verified principal"), "the tool ran with the rewritten text: {out}");
    assert_eq!(rows_containing(&conv, "tool", "arguments were modified by guard echo")?, 1);
    assert_eq!(rows_containing(&conv, "assistant", "say guard-call-rewrite now")?, 1, "history keeps the model's original arguments");
    assert_eq!(audit_count(hw, "call_rewritten", "allow")?, 1);

    // a schema-invalid rewrite is the guard's failure: closed (default) refuses
    let (conv, hw) = (unique("gh-cb"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("guard-call-bad-rewrite"), &unique("k"))?;
    assert!(out.contains("tool call refused: guard echo unavailable"), "{out}");
    assert_eq!(rows_containing(&conv, "tool", DIALLED)?, 0);
    assert_eq!(audit_count(hw, "call_guard_failed", "deny")?, 1);

    // guard-call-fail: isError without a verdict is a closed failure
    let (conv, hw) = (unique("gh-cf"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("guard-call-fail"), &unique("k"))?;
    assert!(out.contains("tool call refused: guard echo unavailable"), "{out}");
    assert_eq!(audit_count(hw, "call_guard_failed", "deny")?, 1);

    // open: the bad rewrite lets the ORIGINAL call through, with no audit row
    admin_put(&admin, &["registry", "put", "capability"], &echo_call_manifest(json!({CALL: {"on_error": "open", "budget_secs": 10}})))?;
    let (conv, hw) = (unique("gh-co"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("guard-call-bad-rewrite"), &unique("k"))?;
    assert!(out.contains("guard-call-bad-rewrite (verified principal"), "the original arguments ran: {out}");
    assert_eq!(guard_audit_total(hw)?, 0, "an open failure writes no audit row");

    // timeout (last: the 1 s store minimum budget; echo sleeps 3 s), closed
    admin_put(&admin, &["registry", "put", "capability"], &echo_call_manifest(json!({CALL: {"budget_secs": 1}})))?;
    let (conv, hw) = (unique("gh-cs"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("guard-call-sleep"), &unique("k"))?;
    assert!(out.contains("tool call refused: guard echo unavailable"), "{out}");
    assert_eq!(audit_count(hw, "call_guard_failed", "deny")?, 1);
    Ok(())
}

const REPLY: &str = "kubeclaw.on_turn_reply";

/// echo declaring only the reply guard, with the given `hook_config` (a PUT is a full replace).
fn echo_reply_manifest(hook_config: Value) -> Value {
    json!({"name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"), "endpoint": ECHO_ENDPOINT,
           "credentials": [], "hooks": [REPLY], "hook_config": hook_config})
}

/// The paired flip of `a_principal_without_the_grant_is_not_guarded`: the SAME principal (no grants at all) and the SAME message,
/// but the hook is `scope: "all"`, so the guard runs and vetoes. The control flips the scope back to `granted` and the turn passes.
#[test]
fn an_all_scope_guard_denies_a_principal_without_the_grant() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("gh-admin-allpre", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf) =
        register(&admin, "allpre", &[], json!({PRE: {"include_text": true, "budget_secs": 10, "scope": "all"}}))?;
    let hw = audit_high_water()?;
    let conv = unique("gh-all");
    let done = adapter.say_done(USER, &conv, "guard-deny please", &unique("k"))?;
    assert_eq!(turn_error_text(&done).as_deref(), Some("echo: the echo guard declined this message"), "{done}");
    assert_eq!(user_rows(&conv)?, 0, "the vetoed message is not stored");
    assert_eq!(audit_count(hw, "turn_denied", "deny")?, 1);

    // control: the same principal under `granted` is not guarded
    admin_put(&admin, &["registry", "put", "capability"], &echo_guard_manifest(json!({PRE: {"include_text": true, "budget_secs": 10}})))?;
    let (conv, hw2) = (unique("gh-all-ctl"), audit_high_water()?);
    let done = adapter.say_done(USER, &conv, "guard-deny please", &unique("k"))?;
    assert!(turn_error_text(&done).is_none(), "scope granted and no grant: not guarded: {done}");
    assert_eq!(user_rows(&conv)?, 1);
    assert_eq!(guard_audit_total(hw2)?, 0);
    Ok(())
}

/// Scenario 5: a user with NO capability grants has the reply withheld by an `all` reply guard; the control (`granted`) delivers it.
#[test]
fn an_all_scope_reply_guard_withholds_for_everyone() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("gh-admin-allreply", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let instance = "http-e2e-gh-allreply";
    let credential = seed_e2e_fixture_with_capability(instance, "gh-allreply-user", &[], &[("echo", ECHO_ENDPOINT, &[REPLY])])?;
    admin_put(&admin, &["registry", "put", "capability"], &echo_reply_manifest(json!({REPLY: {"budget_secs": 10, "scope": "all"}})))?;
    let (adapter, _pf) = start_adapter(instance, &credential)?;
    let hw = audit_high_water()?;
    let conv = unique("gh-ar");
    let done = adapter.say_done(USER, &conv, "please reply-deny this", &unique("k"))?;
    assert_eq!(done["text"], "echo: the echo guard declined this reply", "{done}");
    assert_eq!(audit_count(hw, "reply_denied", "deny")?, 1);
    assert_eq!(rows_containing(&conv, "assistant", "reply-deny")?, 0, "the original reply is not in history");

    // control: under `granted` the same ungranted principal gets the model's reply
    admin_put(&admin, &["registry", "put", "capability"], &echo_reply_manifest(json!({REPLY: {"budget_secs": 10}})))?;
    let (conv, hw2) = (unique("gh-ar-ctl"), audit_high_water()?);
    let done = adapter.say_done(USER, &conv, "please reply-deny this", &unique("k"))?;
    assert!(done["text"].as_str().is_some_and(|t| t.contains("reply-deny")), "an uncovered principal sees the reply: {done}");
    assert_eq!(guard_audit_total(hw2)?, 0);
    Ok(())
}

/// A capabilities-only operator (`admin admin:capabilities`) is refused `403 escalation_refused` setting `scope: "all"`, and
/// replacing a capability that holds one; an operator who also holds `admin admin:roles` may. Both operators are built through
/// the real role and binding CLI, like `admin_read_only.rs`.
#[test]
fn a_capabilities_only_admin_cannot_set_scope_all_and_a_roles_admin_can() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("gh-admin-roles", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let operators = [("gh-caps-operator", "gh-caps-role", vec![json!({"verb": "admin", "resource": "admin:capabilities"})]),
                     ("gh-both-operator", "gh-both-role", vec![json!({"verb": "admin", "resource": "admin:capabilities"}), json!({"verb": "admin", "resource": "admin:roles"})])];
    let _cleanup = OperatorCleanup { admin: &admin, operators: operators.iter().map(|(u, r, _)| (*u, *r)).collect() };
    let tokens = make_operators(&admin, &operators)?;
    let cli = |args: &[&str], stdin: Option<&str>| run_admin_cli(&admin.binary, &admin.addr, args, stdin);
    let put_as = |token: &str, body: &Value| -> Result<(bool, String)> {
        let file = temp_file("op-body", &body.to_string());
        let r = run_admin_cli(&admin.binary, &admin.addr, &["registry", "put", "capability", "--file", file.to_str().unwrap(), "--token", token], None);
        let _ = std::fs::remove_file(&file);
        let (ok, _o, err) = r?;
        Ok((ok, err))
    };
    let all = echo_guard_manifest(json!({PRE: {"include_text": true, "budget_secs": 10, "scope": "all"}}));
    let granted = echo_guard_manifest(json!({PRE: {"include_text": true, "budget_secs": 10}}));

    // positive control: the capabilities-only operator can register the SAME manifest without `all`
    let (ok, err) = put_as(&tokens[0], &granted)?;
    assert!(ok, "a capabilities-only operator may register a grant-scoped guard: {err}");
    // setting `all` is refused, and the stored manifest is unchanged
    let (ok, err) = put_as(&tokens[0], &all)?;
    assert!(!ok, "a capabilities-only operator must not set scope all");
    assert!(err.contains("admin admin:roles"), "the refusal names the verb and grant: {err}");
    let stored = admin.json(&["registry", "get", "capability", "--name", "echo"])?;
    assert!(stored["hook_config"][PRE].get("scope").is_none(), "nothing was written: {stored}");

    // the roles admin may
    let (ok, err) = put_as(&tokens[1], &all)?;
    assert!(ok, "an operator holding admin:roles may set scope all: {err}");
    // and now the capabilities-only operator cannot even replace it with a harmless manifest, or delete it
    let (ok, err) = put_as(&tokens[0], &granted)?;
    assert!(!ok && err.contains("admin admin:roles"), "replacing a capability that has an all hook needs roles: {ok} {err}");
    let (ok, _o, err) = cli(&["registry", "delete", "capability", "--name", "echo", "--token", &tokens[0]], None)?;
    assert!(!ok && err.contains("admin admin:roles"), "deleting it needs roles too: {err}");
    let stored = admin.json(&["registry", "get", "capability", "--name", "echo"])?;
    assert_eq!(stored["hook_config"][PRE]["scope"], "all", "still mandatory: {stored}");

    Ok(())
}

/// `own_runs` is registered by a capabilities-only operator on the two tool hooks (it needs no `admin:roles`), is refused with the
/// fixed texts on the turn hooks and for an unknown value, and a capabilities-only operator still cannot replace an `all` guard,
/// not even with an `own_runs` one. Positive control: the same operator registers `granted` and `own_runs` on the tool hooks.
#[test]
fn an_own_runs_registration_is_refused_on_other_hooks_and_needs_no_roles() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("gh-admin-ownruns", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let operators = [("gh-or-caps-operator", "gh-or-caps-role", vec![json!({"verb": "admin", "resource": "admin:capabilities"})]),
                     ("gh-or-both-operator", "gh-or-both-role", vec![json!({"verb": "admin", "resource": "admin:capabilities"}), json!({"verb": "admin", "resource": "admin:roles"})])];
    let _cleanup = OperatorCleanup { admin: &admin, operators: operators.iter().map(|(u, r, _)| (*u, *r)).collect() };
    let tokens = make_operators(&admin, &operators)?;
    let put_as = |token: &str, body: &Value| -> Result<(bool, String)> {
        let file = temp_file("or-op-body", &body.to_string());
        let r = run_admin_cli(&admin.binary, &admin.addr, &["registry", "put", "capability", "--file", file.to_str().unwrap(), "--token", token], None);
        let _ = std::fs::remove_file(&file);
        let (ok, _o, err) = r?;
        Ok((ok, err))
    };
    let manifest = |hooks: &[&str], hook_config: Value| {
        json!({"name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"), "endpoint": ECHO_ENDPOINT,
               "credentials": [], "hooks": hooks, "hook_config": hook_config})
    };
    let scope = |hook: &str, value: &str| manifest(&[hook], json!({hook: {"scope": value, "budget_secs": 10}}));

    // positive controls: the capabilities-only operator registers granted, then own_runs, on both tool hooks
    for hook in [CALL, RES] {
        let (ok, err) = put_as(&tokens[0], &scope(hook, "granted"))?;
        assert!(ok, "{hook} granted: {err}");
        let (ok, err) = put_as(&tokens[0], &scope(hook, "own_runs"))?;
        assert!(ok, "a capabilities-only operator may register own_runs on {hook}: {err}");
        let stored = admin.json(&["registry", "get", "capability", "--name", "echo"])?;
        assert_eq!(stored["hook_config"][hook]["scope"], "own_runs", "{stored}");
    }
    // the slash spelling is accepted too
    let (ok, err) = put_as(&tokens[0], &manifest(&["kubeclaw/on_tool_call"], json!({"kubeclaw/on_tool_call": {"scope": "own_runs"}})))?;
    assert!(ok, "slash spelling: {err}");

    // refused on the turn hooks with the fixed text, and nothing is written
    let before = admin.json(&["registry", "get", "capability", "--name", "echo"])?;
    for hook in [PRE, REPLY] {
        let (ok, err) = put_as(&tokens[0], &scope(hook, "own_runs"))?;
        assert!(!ok, "{hook}: own_runs is refused");
        let want = format!("hook_config scope own_runs is only allowed on kubeclaw.on_tool_call and kubeclaw.on_tool_result, not {hook}");
        assert!(err.contains(&want), "{hook}: {err}");
    }
    // a value outside the enum is refused by the manifest schema first, with its own message
    let (ok, err) = put_as(&tokens[0], &scope(CALL, "bogus"))?;
    assert!(!ok && err.contains("invalid_manifest") && err.contains("hook_config.kubeclaw.on_tool_call.scope"), "an unknown value: {err}");
    // "" passes the schema (it is what an unreadable stored scope reads as) and is refused with the value text
    let (ok, err) = put_as(&tokens[0], &scope(CALL, ""))?;
    assert!(!ok && err.contains(r#"hook_config scope must be "granted", "all" or "own_runs""#), "an empty value: {err}");
    assert_eq!(admin.json(&["registry", "get", "capability", "--name", "echo"])?, before, "a refused PUT wrote nothing");

    // setting all still needs roles; replacing an all guard needs roles even with an own_runs manifest
    let (ok, err) = put_as(&tokens[0], &scope(CALL, "all"))?;
    assert!(!ok && err.contains("admin admin:roles"), "all needs roles: {err}");
    let (ok, err) = put_as(&tokens[1], &scope(CALL, "all"))?;
    assert!(ok, "positive control: an operator with admin:roles may set all: {err}");
    let (ok, err) = put_as(&tokens[0], &scope(CALL, "own_runs"))?;
    assert!(!ok && err.contains("admin admin:roles"), "replacing an all guard by own_runs needs roles: {err}");
    let stored = admin.json(&["registry", "get", "capability", "--name", "echo"])?;
    assert_eq!(stored["hook_config"][CALL]["scope"], "all", "still mandatory: {stored}");
    let (ok, err) = put_as(&tokens[1], &scope(CALL, "own_runs"))?;
    assert!(ok, "the roles operator may narrow all to own_runs: {err}");
    Ok(())
}

/// Creates each operator (user, role, binding; idempotent re-run) and logs it in; returns the tokens in order. The caller holds an
/// `OperatorCleanup` for the same operators BEFORE calling, so a failure part-way still removes them.
fn make_operators(admin: &AdminSession, operators: &[(&str, &str, Vec<Value>)]) -> Result<Vec<String>> {
    let cli = |args: &[&str], stdin: Option<&str>| run_admin_cli(&admin.binary, &admin.addr, args, stdin);
    let tok = admin.token.as_str();
    let mut tokens = Vec::new();
    for (user, role, perms) in operators {
        // idempotent re-run
        let _ = cli(&["binding", "delete", "--role", role, "--subject-kind", "user", "--subject", user, "--token", tok], None);
        let _ = cli(&["role", "delete", role, "--token", tok], None);
        let _ = psql_scalar(&format!(r#"DELETE FROM "user" WHERE username = '{user}'"#));
        let file = temp_file(&format!("{role}-body"), &json!({"permissions": perms}).to_string());
        let (ok, _o, err) = cli(&["role", "put", role, "--file", file.to_str().unwrap(), "--token", tok], None)?;
        let _ = std::fs::remove_file(&file);
        ensure_ok(ok, "role put", &err)?;
        let password = format!("{user}-password-1");
        let (ok, _o, err) = cli(&["user", "create", "--username", user, "--password-stdin", "--token", tok], Some(&format!("{password}\n")))?;
        ensure_ok(ok, "user create", &err)?;
        let (ok, _o, err) = cli(&["binding", "create", "--role", role, "--subject-kind", "user", "--subject", user, "--token", tok], None)?;
        ensure_ok(ok, "binding create", &err)?;
        let (ok, token, err) = cli(&["login", "--username", user, "--password-stdin"], Some(&format!("{password}\n")))?;
        ensure_ok(ok, "login", &err)?;
        tokens.push(token.trim().to_string());
    }
    Ok(tokens)
}

/// Removes the two operators, their roles and bindings on drop (also when an assertion fails).
struct OperatorCleanup<'a> {
    admin: &'a AdminSession,
    operators: Vec<(&'static str, &'static str)>,
}

impl Drop for OperatorCleanup<'_> {
    fn drop(&mut self) {
        for (user, role) in &self.operators {
            let tok = self.admin.token.as_str();
            let (b, a) = (&self.admin.binary, &self.admin.addr);
            let _ = run_admin_cli(b, a, &["binding", "delete", "--role", role, "--subject-kind", "user", "--subject", user, "--token", tok], None);
            let _ = run_admin_cli(b, a, &["role", "delete", role, "--token", tok], None);
            let _ = psql_scalar(&format!(r#"DELETE FROM "user" WHERE username = '{user}'"#));
        }
    }
}

fn ensure_ok(ok: bool, what: &str, stderr: &str) -> Result<()> {
    if !ok {
        bail!("{what} failed: {stderr}");
    }
    Ok(())
}

/// The peer guard: the SAME image and digest as `echo`, its endpoint carrying `?peer=1` so the echo router serves the peer
/// behaviour (never rewrites, denies `guard-call-evaded`) and verifies tokens against the audience
/// `<capability_name>_peer`, so the registration name must be `echo_peer`; declaring only the tool-call guard with `scope: "all"`.
fn echo_peer_manifest() -> Value {
    json!({"name": "echo_peer", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"), "endpoint": format!("{ECHO_ENDPOINT}?peer=1"),
           "credentials": [], "hooks": [CALL], "hook_config": {CALL: {"scope": "all", "budget_secs": 10}}})
}

/// Like `register_call`, and also registers `echo_peer` (the `all` scope needs the session to hold `admin:roles`).
fn register_peer_pair(admin: &AdminSession, tag: &str, grants: &[&str], cfg: Value) -> Result<(ChannelHttpProcess, PortForward)> {
    let started = register_call(admin, tag, grants, cfg)?;
    admin_put(admin, &["registry", "put", "capability"], &echo_peer_manifest())?;
    Ok(started)
}

/// Every guard audit row after `hw` whose resource matches `resource_like`, in id order, as (resource, verdict, reason).
fn audit_rows_for(hw: i64, resource_like: &str) -> Result<Vec<(String, String, String)>> {
    let joined = psql_scalar(&format!(
        "SELECT coalesce(string_agg(resource || '~' || verdict || '~' || reason, '|' ORDER BY id), '') FROM authz_audit \
         WHERE id > {hw} AND resource LIKE '{resource_like}'"
    ))?;
    Ok(joined
        .split('|')
        .filter(|r| !r.is_empty())
        .map(|r| {
            let mut p = r.splitn(3, '~');
            let mut next = || p.next().unwrap_or_default().to_string();
            (next(), next(), next())
        })
        .collect())
}

/// The first 16 hex characters of the SHA-256 of the compact, key-sorted JSON of `arguments` (serde_json's default map is sorted).
fn digest16(arguments: &Value) -> String {
    let full = hex::encode(Sha256::digest(arguments.to_string().as_bytes()));
    full[..16].to_string()
}

/// Rows of `role` whose content has a string value that BEGINS with `starts` (a JSON string opens with a quote).
fn rows_starting_with(conv: &str, role: &str, starts: &str) -> Result<i64> {
    rows_containing(conv, role, &format!("\"{starts}"))
}

/// One guard's rewrite is judged once more by the other guard: a peer that would deny the rewritten arguments refuses the
/// call, a peer that passes lets it through with the note, the rewriter is not asked again, and the note survives a result
/// guard that replaces the result.
#[test]
fn a_rewrite_is_judged_by_the_other_guard_and_keeps_its_note() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("gh-admin-peer", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin).with_peer();
    let (adapter, _pf) = register_peer_pair(&admin, "peer", &["capability:echo"], json!({CALL: {"budget_secs": 10}}))?;
    let call = |t: &str| format!("CALL_TOOL:echo__echo:{{\"text\":\"{t}\"}}");
    let row = |who: &str, verdict: &str, reason: &str| (format!("guard:{who}"), verdict.to_string(), reason.to_string());

    // 1. echo rewrites `evade` to `evaded`; echo_peer passed the original and denies the rewrite on the second pass.
    let (conv, hw) = (unique("gh-pe"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("x guard-call-evade y"), &unique("k"))?;
    assert!(out.contains("tool call refused by echo_peer"), "{out}");
    assert_eq!(rows_containing(&conv, "tool", DIALLED)?, 0, "echo was never dialled");
    let digest = format!("call_rewritten_digest;args_sha256={}", digest16(&json!({"text": "x guard-call-evaded y"})));
    assert_eq!(
        audit_rows_for(hw, "guard:%")?,
        vec![row("echo", "allow", "call_rewritten"), row("echo", "allow", &digest), row("echo_peer", "deny", "call_denied")]
    );

    // 2. control: echo's one-shot rewrite is not denied by the peer; the call runs with the note and one digest row
    let (conv, hw) = (unique("gh-pc"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("x guard-call-rewrite y"), &unique("k"))?;
    assert!(out.contains("x guard-call-rewritten y (verified principal"), "the tool ran with the rewritten text: {out}");
    assert_eq!(rows_starting_with(&conv, "tool", "arguments were modified by guard echo")?, 1, "{out}");
    let digest = format!("call_rewritten_digest;args_sha256={}", digest16(&json!({"text": "x guard-call-rewritten y"})));
    assert_eq!(audit_rows_for(hw, "guard:%")?, vec![row("echo", "allow", "call_rewritten"), row("echo", "allow", &digest)]);

    // 3. the tag rewrite keeps its trigger: with the rewriter skipped on the second pass the call dispatches with ONE tag
    //    (a coordinator that asked echo again would see a second rewrite and refuse the call as ambiguous)
    let (conv, hw) = (unique("gh-pt"), audit_high_water()?);
    let out = adapter.say(USER, &conv, &call("x guard-call-tag y"), &unique("k"))?;
    assert!(out.contains("x guard-call-tag y [tagged] (verified principal"), "dispatched with the tagged text: {out}");
    assert!(!out.contains("[tagged] [tagged]"), "the rewriter was not asked twice: {out}");
    assert!(!out.contains("guards disagree"), "{out}");
    let digest = format!("call_rewritten_digest;args_sha256={}", digest16(&json!({"text": "x guard-call-tag y [tagged]"})));
    assert_eq!(audit_rows_for(hw, "guard:%")?, vec![row("echo", "allow", "call_rewritten"), row("echo", "allow", &digest)]);

    // 4. note survival: echo also guards results; the redacted result of a rewritten call still leads with the note
    let both = json!({"name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"), "endpoint": ECHO_ENDPOINT,
                      "credentials": [], "hooks": [CALL, RES], "hook_config": {CALL: {"budget_secs": 10}, RES: {"include_content": true, "budget_secs": 10}}});
    admin_put(&admin, &["registry", "put", "capability"], &both)?;
    let conv = unique("gh-pn");
    let out = adapter.say(USER, &conv, &call("x guard-call-rewrite guard-redact y"), &unique("k"))?;
    assert!(out.contains("[redacted by echo]"), "{out}");
    assert_eq!(rows_containing(&conv, "tool", "[redacted by echo]")?, 1);
    assert_eq!(rows_containing(&conv, "tool", "guard-redact")?, 0, "the original result text is gone");
    assert_eq!(rows_starting_with(&conv, "tool", "arguments were modified by guard echo")?, 1, "the note survives the replacement: {out}");
    Ok(())
}
