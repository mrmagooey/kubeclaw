// e2e/tests/tool_approval.rs
//
// Tool approval (docs/specs/2026-10-22-v2-tool-approval.md section 8) against the real cluster and the real
// `reference/channel-http`: the prompt reaches the user as a one-shot unsolicited turn (read back through
// `GET /unsolicited`), `/approve` and `/deny` are intercepted by the coordinator, and the gated call runs or is refused.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` built from this branch (coordinator + migration 0052; the echo
// capability and `tool-http-get:e2e`) and `--test-threads=1`. Expiry is integration-only; this suite asserts the default
// text `in 120 seconds` (KUBECLAW_APPROVAL_TIMEOUT_SECONDS unset on the cluster).
// The cluster's coordinator runs KUBECLAW_APPROVAL_MAX_ARGS_BYTES=8000 (e2e/manifests/kustomization.yaml); the default-4000
// boundary is integration-only.
//
// A registry tool is flagged with a direct UPDATE of `tool_manifest.requires_approval`: the admin API refuses the
// `:e2e`-tagged image the fixture tool carries, so `registry put tool` cannot round-trip it. A Drop guard resets the flag
// (and echo's `approval_tools`) so a failing test leaves the shared cluster clean.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const NATIVE_USER: &str = "e2e-user";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const SUMMARISE_ENDPOINT: &str = "http://capability-summarise.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const ADMIN: &str = "approval-admin";
const ADMIN_PW: &str = "approval-admin-password-1";
const GET_CALL: &str = "CALL_TOOL:http_get:{\"path\":\"/get\"}";
const PROMPT_HEAD: &str = "Approval needed: the assistant wants to run the tool http_get with these arguments:";
const ON_TOOL_CALL: &str = "kubeclaw.on_tool_call";
const ECHO_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const BUDGET: Duration = Duration::from_secs(60);

#[derive(Default, Clone, Copy)]
struct Opts {
    /// Flag `http_get` with `requires_approval`.
    flag_http_get: bool,
    /// Register echo (+ summarise using echo) and flag echo's `echo` tool with `--capability-approval-tools`.
    echo_capabilities: bool,
    /// Register echo declaring `kubeclaw.on_tool_call` (and grant it), with NO `approval_tools`: any prompt is the guard's ask.
    guard_call: bool,
    /// With `echo_capabilities`: also grant `capability:summarise` so a turn can call `summarise__summarise_via_echo`,
    /// which nested-calls echo's flagged `echo` tool through the gateway's `/mcp`.
    nested: bool,
}

/// Resets everything a test flagged, and sweeps its conversations and schedules, pass or fail.
struct Guard {
    channel: String,
}

impl Guard {
    fn sweep(&self) {
        let ch = &self.channel;
        for sql in [
            "UPDATE tool_manifest SET requires_approval = false WHERE name = 'http_get'".to_string(),
            "UPDATE capability_manifest SET approval_tools = '[]'::jsonb WHERE name = 'echo'".to_string(),
            format!(
                "DELETE FROM role WHERE name LIKE 'schedule-invoke-%' AND EXISTS (SELECT 1 FROM schedule s \
                 WHERE s.channel_instance_id = '{ch}' AND role.name LIKE 'schedule-invoke-' || s.id::text || '-%')"
            ),
            format!("DELETE FROM schedule WHERE channel_instance_id = '{ch}'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{ch}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("tool_approval cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.sweep();
    }
}

struct Env {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
    _guard: Guard,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Env {
    fn start(channel: &str, user: &str, opts: Opts) -> Result<Env> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        ensure_control_plane()?;
        let _ring = shared_ring();
        let guard = Guard { channel: channel.to_string() };
        guard.sweep();
        let mut grants: Vec<&str> = vec![];
        let mut caps: Vec<(&str, &str, &[&str])> = vec![];
        let mut extra: Vec<&str> = vec![
            "--grant-tool",
            "http_get",
            "--grant-tool",
            "kubeclaw/schedule_turn",
            "--register-tool",
            "http_get:tool-http-get:e2e:echo-passthrough",
        ];
        if opts.echo_capabilities {
            grants.push("capability:echo");
            if opts.nested {
                grants.push("capability:summarise");
            }
            caps.push(("echo", ECHO_ENDPOINT, &[]));
            caps.push(("summarise", SUMMARISE_ENDPOINT, &[]));
            extra.extend([
                "--capability-uses",
                r#"summarise:{"capabilities":["echo"]}"#,
                "--capability-approval-tools",
                "echo:echo",
            ]);
            ensure!(
                wait_for_deployment("capability-echo", Duration::from_secs(120)) == RolloutOutcome::Ready,
                "capability-echo never became Ready"
            );
        }
        if opts.guard_call {
            grants.push("capability:echo");
            caps.push(("echo", ECHO_ENDPOINT, &[ON_TOOL_CALL]));
            ensure!(
                wait_for_deployment("capability-echo", Duration::from_secs(120)) == RolloutOutcome::Ready,
                "capability-echo never became Ready"
            );
        }
        let credential = seed_e2e_fixture_with_capability_and(channel, user, &grants, &caps, &extra)?;
        if opts.flag_http_get {
            let tag = psql_scalar("UPDATE tool_manifest SET requires_approval = true WHERE name = 'http_get'")?;
            ensure!(tag == "UPDATE 1", "flagging http_get: unexpected psql tag {tag:?}");
        }
        let credential_file = write_temp_credential(&format!("approval-{channel}"), &credential);
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(
            &binary,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            channel,
            &credential_file,
        )?;
        Ok(Env {
            adapter,
            _coord_pf: coord_pf,
            _guard: guard,
            _serial: serial,
        })
    }

    /// Posts `text` as the fixture user on a thread; the handle yields the turn's final text.
    fn bg(&self, conv: &str, text: &str) -> std::thread::JoinHandle<Result<String>> {
        self.adapter.say_in_background(NATIVE_USER, conv, text, &unique("ap-key"))
    }

    /// The owner's reply to a command (`/approve CODE`): the final event as `text + error`.
    fn command(&self, user: &str, conv: &str, text: &str) -> Result<String> {
        let (status, body) = self.adapter.say_raw(user, conv, text, &unique("ap-cmd"))?;
        ensure!(status < 500, "{text:?} as {user}: HTTP {status}: {body}");
        let last = parse_sse_events(&body).pop().unwrap_or(Value::Null);
        Ok(format!(
            "{} {} {}",
            last["text"].as_str().unwrap_or_default(),
            last["error"].as_str().unwrap_or_default(),
            if last.is_null() { body.as_str() } else { "" }
        )
        .trim()
        .to_string())
    }

    /// Waits (60 s) for an approval prompt for `tool` at /unsolicited past index `skip`; returns its text and the next skip.
    fn wait_prompt(&self, tool: &str, skip: usize) -> Result<(String, usize)> {
        let needle = format!("the tool {tool} with these arguments:");
        wait_until(
            &format!("an approval prompt for {tool}"),
            BUDGET,
            Duration::from_millis(500),
            || {
                let ends = self.adapter.unsolicited()?;
                Ok(ends.iter().enumerate().skip(skip).find_map(|(i, e)| {
                    let t = e["text"].as_str()?;
                    (t.starts_with("Approval needed:") && t.contains(&needle)).then(|| (t.to_string(), i + 1))
                }))
            },
            || {
                self.adapter
                    .unsolicited()
                    .map(|v| Value::Array(v).to_string())
                    .unwrap_or_else(|e| format!("(/unsolicited unreadable: {e:#})"))
            },
        )
    }

    fn prompts(&self, tool: &str) -> Result<usize> {
        let needle = format!("the tool {tool} with these arguments:");
        Ok(self
            .adapter
            .unsolicited()?
            .iter()
            .filter(|e| e["text"].as_str().is_some_and(|t| t.starts_with("Approval needed:") && t.contains(&needle)))
            .count())
    }
}

fn join(h: std::thread::JoinHandle<Result<String>>) -> Result<String> {
    h.join().map_err(|_| anyhow!("background turn thread panicked"))?
}

fn audit_high_water() -> Result<i64> {
    psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .parse()
        .context("max(authz_audit.id)")
}

/// Rows after `hw` for the approval resource with this reason and verdict.
fn audit_count(hw: i64, resource: &str, reason: &str, verdict: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource = 'approval:{resource}' AND reason = '{reason}' \
         AND verdict = '{verdict}' AND verb = 'invoke'"
    ))?
    .parse()
    .context("audit count")
}

fn check_prompt(prompt: &str, tool: &str) -> Result<String> {
    ensure!(
        prompt.starts_with(&PROMPT_HEAD.replace("http_get", tool)),
        "prompt does not start as the template: {prompt:?}"
    );
    ensure!(prompt.ends_with("(in 120 seconds)."), "prompt does not end with the default expiry: {prompt:?}");
    let code = approval_prompt_code(prompt);
    ensure!(code.len() == 6, "no 6-character code in the prompt: {prompt:?}");
    ensure!(prompt.contains(&format!("To refuse it, reply: /deny {code}")), "no deny line: {prompt:?}");
    Ok(code)
}

#[test]
fn the_approval_code_is_read_from_a_prompt() {
    let p = "x\n\nTo allow it, reply: /approve ABC234\nTo refuse it, reply: /deny ABC234\nThis request expires";
    assert_eq!(approval_prompt_code(p), "ABC234");
    assert_eq!(approval_prompt_code("no prompt here"), "");
}

#[test]
fn registry_tool_approve_then_deny() -> Result<()> {
    ensure_control_plane()?;
    let env = Env::start("approval-reg", "approval-reg-user", Opts { flag_http_get: true, ..Opts::default() })?;
    let conv = unique("ap-conv");
    let hw = audit_high_water()?;

    // Approve.
    let h = env.bg(&conv, GET_CALL);
    let (prompt, seen) = env.wait_prompt("http_get", 0)?;
    let code = check_prompt(&prompt, "http_get")?;
    ensure!(prompt.contains("{\"path\":\"/get\"}"), "canonical args missing: {prompt:?}");
    ensure!(!h.is_finished(), "the turn must be blocked awaiting approval");
    let reply = env.command(NATIVE_USER, &conv, &format!("/approve {code}"))?;
    ensure!(reply.contains("Approved."), "approve reply: {reply:?}");
    let out = join(h)?;
    ensure!(out.contains("url"), "the approved tool's output (httpbin /get echoes `url`) is missing: {out:?}");
    ensure!(
        audit_count(hw, "http_get", "approved", "allow")? == 1,
        "expected exactly one approved/allow audit row"
    );

    // Deny: the tool must not run.
    let jobs_before = job_names()?;
    let h = env.bg(&conv, GET_CALL);
    let (prompt, _) = env.wait_prompt("http_get", seen)?;
    let code = check_prompt(&prompt, "http_get")?;
    let reply = env.command(NATIVE_USER, &conv, &format!("/deny {code}"))?;
    ensure!(reply.contains("Denied."), "deny reply: {reply:?}");
    let out = join(h)?;
    ensure!(out.contains("The user declined this tool call."), "declined text missing: {out:?}");
    ensure!(!out.contains("\"url\""), "a denied call must not produce tool output: {out:?}");
    let new_jobs: Vec<_> = job_names()?.into_iter().filter(|j| !jobs_before.contains(j)).collect();
    ensure!(new_jobs.is_empty(), "a denied call created Job(s): {new_jobs:?}");
    ensure!(audit_count(hw, "http_get", "declined", "deny")? == 1, "expected exactly one declined/deny audit row");
    Ok(())
}

#[test]
fn wrong_sender_and_wrong_code() -> Result<()> {
    ensure_control_plane()?;
    let env = Env::start("approval-wrong", "approval-wrong-user", Opts { flag_http_get: true, ..Opts::default() })?;
    let conv = unique("ap-conv");
    let h = env.bg(&conv, GET_CALL);
    let (prompt, _) = env.wait_prompt("http_get", 0)?;
    let code = check_prompt(&prompt, "http_get")?;

    // A second native identity on the same http conversation presents the right code: it must never approve. The
    // refusal text is the coordinator's (no-match, or conversation_not_owned for an owned conversation).
    let other = env.command("approval-intruder", &conv, &format!("/approve {code}"))?;
    ensure!(!other.contains("Approved."), "another sender must not be able to approve: {other:?}");

    // The owner with a wrong code gets the single no-match reply.
    let wrong = env.command(NATIVE_USER, &conv, "/approve ZZZZZZ")?;
    ensure!(wrong.contains("No pending approval matches that code."), "wrong-code reply: {wrong:?}");

    // Neither decided anything: the turn is still pending until the owner approves with the right code.
    ensure!(!h.is_finished(), "a wrong sender or wrong code must not resolve the pending turn");
    let reply = env.command(NATIVE_USER, &conv, &format!("/approve {code}"))?;
    ensure!(reply.contains("Approved."), "owner approve reply: {reply:?}");
    let out = join(h)?;
    ensure!(out.contains("url"), "the approved tool's output is missing: {out:?}");
    // Already decided: the same code now takes the same no-match path.
    let again = env.command(NATIVE_USER, &conv, &format!("/approve {code}"))?;
    ensure!(again.contains("No pending approval matches that code."), "second approve reply: {again:?}");
    Ok(())
}

#[test]
fn capability_path() -> Result<()> {
    ensure_control_plane()?;
    let env = Env::start("approval-cap", "approval-cap-user", Opts { echo_capabilities: true, ..Opts::default() })?;
    let conv = unique("ap-conv");
    let hw = audit_high_water()?;

    let h = env.bg(&conv, "CALL_TOOL:echo__echo:{\"text\":\"approve-me\"}");
    let (prompt, _) = env.wait_prompt("echo__echo", 0)?;
    ensure!(prompt.contains("{\"text\":\"approve-me\"}"), "canonical args missing: {prompt:?}");
    let code = approval_prompt_code(&prompt);
    ensure!(code.len() == 6, "no code in the prompt: {prompt:?}");
    let reply = env.command(NATIVE_USER, &conv, &format!("/approve {code}"))?;
    ensure!(reply.contains("Approved."), "approve reply: {reply:?}");
    let out = join(h)?;
    ensure!(out.contains("approve-me (verified principal"), "the echo output is missing: {out:?}");
    ensure!(audit_count(hw, "echo__echo", "approved", "allow")? == 1, "expected one approved audit row for echo__echo");

    // An ungated tool of the same capability runs with no prompt.
    let before = env.prompts("echo__whoami")?;
    let reply = env.adapter.say(NATIVE_USER, &conv, "CALL_TOOL:echo__whoami:{}", &unique("ap-key"))?;
    ensure!(reply.contains("tool result received"), "whoami should run unprompted: {reply:?}");
    ensure!(env.prompts("echo__whoami")? == before, "an ungated tool must not prompt");
    let any: i64 = psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource = 'approval:echo__whoami'"
    ))?
    .parse()
    .context("audit count")?;
    ensure!(any == 0, "an ungated tool must leave no approval audit row of any reason, found {any}");
    Ok(())
}

/// The approval row of `tool` for this channel created at or after `since` (a database timestamp), polled until `want` accepts its
/// state: the row is written by a task after the prompt is delivered, so a single query right after the prompt can see nothing or an
/// older run's row.
fn approval_row_when(channel: &str, tool: &str, since: &str, want: impl Fn(&str) -> bool) -> Result<(Value, String, String)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let row = psql_scalar(&format!(
            "SELECT coalesce((SELECT json_build_array(source, state, coalesce(resolution, ''))::text FROM approval_request \
             WHERE channel_instance = '{channel}' AND tool = '{tool}' AND created_at >= '{since}'::timestamptz ORDER BY created_at DESC LIMIT 1), '')"
        ))?;
        if !row.is_empty() {
            let v: Value = serde_json::from_str(&row).with_context(|| format!("approval row {row:?}"))?;
            let state = v[1].as_str().unwrap_or_default().to_string();
            if want(&state) {
                return Ok((v[0].clone(), state, v[2].as_str().unwrap_or_default().to_string()));
            }
        }
        ensure!(std::time::Instant::now() < deadline, "approval row of {tool} on {channel} never reached the wanted state (last: {row:?})");
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// The prompt for a nested call: the template without the fixed expiry (a nested wait is bounded by the delegation token).
fn check_nested_prompt(prompt: &str, tool: &str, caller: &str) -> Result<String> {
    ensure!(
        prompt.contains(&format!("This call is made by {caller}, not by the assistant directly.")),
        "the prompt does not name the calling capability: {prompt:?}"
    );
    ensure!(
        prompt.starts_with(&PROMPT_HEAD.replace("http_get", tool)),
        "prompt does not start as the template: {prompt:?}"
    );
    let code = approval_prompt_code(prompt);
    ensure!(code.len() == 6, "no 6-character code in the prompt: {prompt:?}");
    ensure!(prompt.contains(&format!("To refuse it, reply: /deny {code}")), "no deny line: {prompt:?}");
    Ok(code)
}

const VIA_ECHO: &str = "summarise__summarise_via_echo";

/// C7: summarise nested-calls echo's flagged `echo` tool through `/mcp` during the user's live Inbound turn. The user is
/// prompted on the channel; `/approve` lets the callee run and the result flows back through summarise to the model.
#[test]
fn nested_gated_call_waits_for_approve_and_runs() -> Result<()> {
    ensure_control_plane()?;
    let ch = "approval-nest-ok";
    let env = Env::start(ch, "approval-nest-ok-user", Opts { echo_capabilities: true, nested: true, ..Opts::default() })?;
    let conv = unique("ap-conv");
    let hw = audit_high_water()?;
    let since = psql_scalar("SELECT now()::text")?;

    let h = env.bg(&conv, &format!("CALL_TOOL:{VIA_ECHO}:{{\"text\":\"nested-approve-me\"}}"));
    let (prompt, _) = env.wait_prompt("echo__echo", 0)?;
    let code = check_nested_prompt(&prompt, "echo__echo", "capability:summarise")?;
    ensure!(prompt.contains("{\"text\":\"nested-approve-me\"}"), "canonical args missing: {prompt:?}");
    let (source, state, _) = approval_row_when(ch, "echo__echo", &since, |s| s == "pending")?;
    ensure!(state == "pending", "row state while waiting: {state}");
    ensure!(audit_count(hw, "echo__echo", "approved", "allow")? == 0, "nothing may be approved before /approve");
    ensure!(
        source == json!({"kind": "gateway", "capability": "echo", "caller": "capability:summarise"}),
        "row source: {source}"
    );
    let reply = env.command(NATIVE_USER, &conv, &format!("/approve {code}"))?;
    ensure!(reply.contains("Approved."), "approve reply: {reply:?}");
    let out = join(h)?;
    ensure!(out.contains("nested-approve-me (verified principal"), "the echo output is missing: {out:?}");
    let (_, state, resolution) = approval_row_when(ch, "echo__echo", &since, |s| s != "pending")?;
    ensure!(state == "approved" && resolution == "channel", "row after approve: {state}/{resolution}");
    ensure!(audit_count(hw, "echo__echo", "approved", "allow")? == 1, "expected one approved audit row for echo__echo");
    Ok(())
}

/// C7: `/deny` refuses the nested call: summarise gets the declined text as an error result and echo never runs.
#[test]
fn nested_gated_call_is_refused_on_deny() -> Result<()> {
    ensure_control_plane()?;
    let ch = "approval-nest-no";
    let env = Env::start(ch, "approval-nest-no-user", Opts { echo_capabilities: true, nested: true, ..Opts::default() })?;
    let conv = unique("ap-conv");
    let hw = audit_high_water()?;
    let since = psql_scalar("SELECT now()::text")?;

    let h = env.bg(&conv, &format!("CALL_TOOL:{VIA_ECHO}:{{\"text\":\"nested-deny-me\"}}"));
    let (prompt, _) = env.wait_prompt("echo__echo", 0)?;
    let code = check_nested_prompt(&prompt, "echo__echo", "capability:summarise")?;
    let reply = env.command(NATIVE_USER, &conv, &format!("/deny {code}"))?;
    ensure!(reply.contains("Denied."), "deny reply: {reply:?}");
    let out = join(h)?;
    ensure!(out.contains("The user declined this tool call."), "declined text missing: {out:?}");
    ensure!(!out.contains("(verified principal"), "a declined nested call must not run the callee: {out:?}");
    let (source, state, resolution) = approval_row_when(ch, "echo__echo", &since, |s| s != "pending")?;
    ensure!(state == "denied" && resolution == "channel", "row after deny: {state}/{resolution}");
    ensure!(source["kind"] == "gateway", "row source: {source}");
    ensure!(audit_count(hw, "echo__echo", "declined", "deny")? == 1, "expected one declined/deny row; final: {out:?}");
    ensure!(audit_count(hw, "echo__echo", "approved", "allow")? == 0, "no approved row expected; final: {out:?}");
    Ok(())
}

/// On drop, puts the shared `echo` registration back as it was (the admin CLI's exit status is checked and reported).
struct RestoreEcho<'a> {
    admin: &'a AdminSession,
    /// `Some(None)` = confirmed absent (delete on drop); `Some(Some(m))` = put `m` back; `None` = snapshot failed, restore nothing.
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

    fn put(admin: &AdminSession, manifest: &Value) -> Result<()> {
        let file = tmp_json("restore-echo", manifest);
        let result = cli(admin, &["registry", "put", "capability", "--file", file.to_str().unwrap()]);
        let _ = std::fs::remove_file(&file);
        result.map(|_| ())
    }
}

impl Drop for RestoreEcho<'_> {
    fn drop(&mut self) {
        let result = match &self.original {
            None => return,
            Some(Some(m)) => Self::put(self.admin, m),
            Some(None) => cli(self.admin, &["registry", "delete", "capability", "--name", "echo"]).map(|_| ()),
        };
        if let Err(e) = result {
            eprintln!("RestoreEcho: restoring echo's registration failed: {e:#}");
        }
    }
}

/// Rows after `hw` for `guard:echo` with this reason and verdict.
fn guard_audit_count(hw: i64, reason: &str, verdict: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource = 'guard:echo' AND reason = '{reason}' \
         AND verdict = '{verdict}' AND verb = 'invoke'"
    ))?
    .parse()
    .context("guard audit count")
}

/// A guard's `ask` (docs/specs/2026-11-12-v2-tool-call-ask.md sections 3 and 4.4): echo's `kubeclaw.on_tool_call` guard, registered
/// closed and with the echo tool NOT statically gated, holds the call for the user's approval. `/approve` runs it, `/deny` refuses it.
#[test]
fn a_guard_ask_prompts_and_approve_runs_deny_refuses() -> Result<()> {
    ensure_control_plane()?;
    let admin = admin_session("approval-admin-ask", ADMIN_PW)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let env = Env::start("approval-ask", "approval-ask-user", Opts { guard_call: true, ..Opts::default() })?;
    // The seed registered echo with the hook; re-register it closed with a roomy budget (a PUT is a full replace, so no approval_tools).
    RestoreEcho::put(
        &admin,
        &json!({"name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{ECHO_DIGEST}"), "endpoint": ECHO_ENDPOINT,
                "credentials": [], "hooks": [ON_TOOL_CALL], "hook_config": {ON_TOOL_CALL: {"on_error": "closed", "budget_secs": 10}}}),
    )?;
    let conv = unique("ap-conv");
    let hw = audit_high_water()?;
    let call = |t: &str| format!("CALL_TOOL:echo__echo:{{\"text\":\"{t}\"}}");

    // Turn 1: approve.
    let h = env.bg(&conv, &call("run guard-call-ask-reason once"));
    let (prompt, seen) = env.wait_prompt("echo__echo", 0)?;
    let code = check_prompt(&prompt, "echo__echo")?;
    ensure!(prompt.contains("approval requested by guard echo"), "no ask line: {prompt:?}");
    ensure!(
        prompt.contains("reason given by guard echo: \"echo asks for confirmation\""),
        "no reason line: {prompt:?}"
    );
    ensure!(!h.is_finished(), "the turn must be blocked awaiting approval; prompt: {prompt:?}");
    let reply = env.command(NATIVE_USER, &conv, &format!("/approve {code}"))?;
    ensure!(reply.contains("Approved."), "approve reply: {reply:?}");
    let out = join(h)?;
    ensure!(out.contains("run guard-call-ask-reason once (verified principal"), "the echo output is missing: {out:?}");
    ensure!(guard_audit_count(hw, "call_asked", "allow")? == 1, "expected one guard:echo call_asked/allow row after turn 1; final: {out:?}");
    ensure!(audit_count(hw, "echo__echo", "approved", "allow")? == 1, "expected one approved/allow row; final: {out:?}");

    // Turn 2: deny.
    let h = env.bg(&conv, &call("run guard-call-ask-reason twice"));
    let (prompt, _) = env.wait_prompt("echo__echo", seen)?;
    let code = check_prompt(&prompt, "echo__echo")?;
    ensure!(prompt.contains("approval requested by guard echo"), "no ask line on turn 2: {prompt:?}");
    let reply = env.command(NATIVE_USER, &conv, &format!("/deny {code}"))?;
    ensure!(reply.contains("Denied."), "deny reply: {reply:?}");
    let out = join(h)?;
    ensure!(out.contains("The user declined this tool call."), "declined text missing: {out:?}");
    ensure!(!out.contains("(verified principal"), "a declined call must not run the tool: {out:?}");
    ensure!(guard_audit_count(hw, "call_asked", "allow")? == 2, "expected two call_asked/allow rows after turn 2; final: {out:?}");
    ensure!(audit_count(hw, "echo__echo", "approved", "allow")? == 1, "approved rows changed on deny; final: {out:?}");
    ensure!(audit_count(hw, "echo__echo", "declined", "deny")? == 1, "expected one declined/deny row; final: {out:?}");
    Ok(())
}

/// Sends `CALL_TOOL:echo__echo` with `n` `a` characters as the text argument. The canonical arguments are
/// `{"text":"<n a's>"}`, i.e. n + 11 bytes: 6011 for n = 6000 (under the cluster's 8000), 9011 for n = 9000 (over it).
/// fake-llm splits the directive at the second `:` and parses the rest as JSON, so a long string needs no escaping.
fn long_echo_call(n: usize) -> String {
    format!("CALL_TOOL:echo__echo:{{\"text\":\"{}\"}}", "a".repeat(n))
}

#[test]
fn a_long_gated_call_under_the_raised_ceiling_is_prompted_and_runs() -> Result<()> {
    ensure_control_plane()?;
    let env = Env::start("approval-long", "approval-long-user", Opts { echo_capabilities: true, ..Opts::default() })?;
    let conv = unique("ap-conv");
    let run = "a".repeat(6000);

    let h = env.bg(&conv, &long_echo_call(6000));
    let (prompt, _) = env.wait_prompt("echo__echo", 0)?;
    ensure!(prompt.contains(&run), "the prompt does not carry the full 6000-character run: {prompt:?}");
    let code = approval_prompt_code(&prompt);
    ensure!(code.len() == 6, "no code in the prompt: {prompt:?}");
    let reply = env.command(NATIVE_USER, &conv, &format!("/approve {code}"))?;
    ensure!(reply.contains("Approved."), "approve reply: {reply:?}");
    let out = join(h)?;
    ensure!(out.contains(&run), "the echoed run is missing from the final reply: {out:?}");
    Ok(())
}

#[test]
fn a_gated_call_over_the_raised_ceiling_is_refused_without_a_prompt() -> Result<()> {
    ensure_control_plane()?;
    let ch = "approval-toolong";
    let env = Env::start(ch, "approval-toolong-user", Opts { echo_capabilities: true, ..Opts::default() })?;
    let conv = unique("ap-conv");
    let hw = audit_high_water()?;
    let before = env.prompts("echo__echo")?;

    let reply = env.adapter.say(NATIVE_USER, &conv, &long_echo_call(9000), &unique("ap-key"))?;
    ensure!(env.prompts("echo__echo")? == before, "an over-ceiling call must not prompt; final event: {reply:?}");
    let refused = psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = '{ch}' AND c.conversation_ref = '{conv}' \
         AND m.content::text LIKE '%This tool call needs approval but its arguments are too large to review.%'"
    ))?;
    ensure!(refused != "0", "no tool row carries the too-large refusal; final event: {reply:?}");
    let n = audit_count(hw, "echo__echo", "args_too_large", "deny")?;
    ensure!(n == 1, "expected exactly one args_too_large/deny audit row, found {n}; final event: {reply:?}");
    Ok(())
}

// ---- gateway ----

fn tmp_json(name: &str, v: &Value) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("kubeclaw-e2e-approval-{name}-{}.json", std::process::id()));
    std::fs::write(&p, v.to_string()).expect("write temp json");
    p
}

fn cli(admin: &AdminSession, args: &[&str]) -> Result<String> {
    let mut full = args.to_vec();
    full.extend(["--token", &admin.token]);
    let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &full, None)?;
    ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
    Ok(out)
}

/// Restores what `gateway_refusal` mutated on the shared cluster: summarise's `uses`, echo's `approval_tools`, and the
/// role/binding it created. Created BEFORE the first mutation.
struct GatewayGuard {
    admin: AdminSession,
    /// summarise's `uses` JSON before the seed (empty when it was not registered).
    prior_uses: String,
}

impl Drop for GatewayGuard {
    fn drop(&mut self) {
        let _ = cli(
            &self.admin,
            &["binding", "delete", "--role", GW_ROLE, "--subject-kind", "user", "--subject", "svc:summarise"],
        );
        let _ = cli(&self.admin, &["role", "delete", GW_ROLE]);
        let mut sqls = vec!["UPDATE capability_manifest SET approval_tools = '[]'::jsonb WHERE name = 'echo'".to_string()];
        if !self.prior_uses.is_empty() {
            sqls.push(format!(
                "UPDATE capability_manifest SET uses = '{}'::jsonb WHERE name = 'summarise'",
                self.prior_uses.replace('\'', "''")
            ));
        }
        for sql in sqls {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("gateway_refusal cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

const GW_ROLE: &str = "approval-svc-echo";

#[test]
fn gateway_refusal() -> Result<()> {
    ensure_control_plane()?;
    // No channel-http adapter is needed: the caller is svc:summarise's service token posting to the gateway.
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let _ring = shared_ring();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let prior_uses = psql_scalar("SELECT uses::text FROM capability_manifest WHERE name = 'summarise'")?;
    let _guard = GatewayGuard { admin, prior_uses };
    let admin = &_guard.admin;
    ensure!(
        wait_for_deployment("capability-echo", Duration::from_secs(120)) == RolloutOutcome::Ready,
        "capability-echo never became Ready"
    );
    // summarise `uses` echo; echo's `echo` tool is flagged.
    seed_e2e_fixture_with_capability_and(
        "approval-gw",
        "approval-gw-user",
        &["capability:echo"],
        &[("echo", ECHO_ENDPOINT, &[]), ("summarise", SUMMARISE_ENDPOINT, &[])],
        &[
            "--capability-uses",
            r#"summarise:{"capabilities":["echo"]}"#,
            "--capability-approval-tools",
            "echo:echo",
        ],
    )?;
    let role = tmp_json("role", &json!({"permissions": [{"verb": "invoke", "resource": "capability:echo"}]}));
    cli(admin, &["role", "put", GW_ROLE, "--file", role.to_str().unwrap()])?;
    let _ = std::fs::remove_file(&role);
    // Minting the service token creates svc:summarise (idempotent); it must exist before the binding names it, or this
    // test depends on another file having minted one earlier on the same shard.
    let token = mint_service_token(admin, "summarise")?;
    // Delete first (a leftover from a crashed run), then create strictly: any create failure is a real failure.
    let _ = cli(admin, &["binding", "delete", "--role", GW_ROLE, "--subject-kind", "user", "--subject", "svc:summarise"]);
    cli(admin, &["binding", "create", "--role", GW_ROLE, "--subject-kind", "user", "--subject", "svc:summarise"])?;
    let broker = PortForward::start("broker", 8443)?;
    let call = |name: &str, args: Value| -> Result<(u16, Value)> {
        let (status, body) = gateway_post_via_broker(
            broker.local_port,
            "/mcp",
            &token,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}),
        )?;
        Ok((status, serde_json::from_str(&body).unwrap_or(Value::String(body))))
    };

    // Control: the ungated tool of the same capability is callable through the same token.
    let (status, v) = call("echo__whoami", json!({}))?;
    ensure!(status == 200, "control echo__whoami: HTTP {status}: {v}");

    let hw = audit_high_water()?;
    let (status, v) = call("echo__echo", json!({"text": "workload"}))?;
    ensure!(status == 403, "a gated tool through the gateway must be 403, got {status}: {v}");
    ensure!(v.to_string().contains("approval_required"), "refusal must be approval_required: {v}");
    ensure!(
        audit_count(hw, "echo__echo", "workload_call", "deny")? >= 1,
        "no workload_call deny audit row for approval:echo__echo"
    );
    Ok(())
}

#[test]
fn scheduled_turn_auto_denies() -> Result<()> {
    ensure_control_plane()?;
    let ch = "approval-sched";
    let env = Env::start(ch, "approval-sched-user", Opts { flag_http_get: true, ..Opts::default() })?;
    let conv = unique("ap-conv");
    let hw = audit_high_water()?;
    let jobs_before = job_names()?;
    let fire_at = chrono::Utc::now() + chrono::Duration::seconds(10);
    let args = json!({"payload": GET_CALL, "at": fire_at.to_rfc3339()});
    let reply = env.adapter.say(NATIVE_USER, &conv, &format!("CALL_TOOL:kubeclaw/schedule_turn:{args}"), &unique("ap-key"))?;
    ensure!(reply.contains("schedule_id"), "schedule_turn did not create a schedule: {reply:?}");

    // The fired turn has no user present: the call is refused with `no_user` and nobody is prompted.
    wait_until(
        "the scheduled turn's http_get call refused as no_user",
        Duration::from_secs(120),
        Duration::from_secs(3),
        || {
            let n = psql_scalar(&format!(
                "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
                 WHERE c.channel_instance_id = '{ch}' AND c.conversation_ref = '{conv}' \
                 AND m.content::text LIKE '%no user is present to approve it%'"
            ))?;
            Ok((n != "0").then_some(()))
        },
        || "(no message with the no_user text yet)".to_string(),
    )?;
    ensure!(env.prompts("http_get")? == 0, "an unattended turn must not prompt");
    ensure!(audit_count(hw, "http_get", "no_user", "deny")? >= 1, "no no_user deny audit row");
    let new_jobs: Vec<_> = job_names()?.into_iter().filter(|j| !jobs_before.contains(j)).collect();
    ensure!(new_jobs.is_empty(), "the refused scheduled call created Job(s): {new_jobs:?}");
    Ok(())
}
