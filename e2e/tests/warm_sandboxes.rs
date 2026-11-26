//! Warm sandboxes end to end (docs/specs/2026-11-26-v2-warm-sandboxes.md section 5). Vehicle: `tool-sandbox-fixture:e2e`, an alpine
//! image whose busybox supplies `/bin/touch`, `/bin/ls`, `/bin/sleep`, `/bin/cat` and `/bin/echo`. Like e2e/tests/sandbox_exec.rs the
//! sandboxes are seeded straight into `sandbox_manifest` (the admin route requires a digest-pinned image; the admin routes are covered
//! by the coordinator integration tests): `box-warm` (`network: none`, `approval: never`, `warm {idle_seconds: 60, max_seconds: 600}`)
//! and `box-first` (`approval: first_use`, allowlist `/bin/cat /bin/echo`). The e2e overlay (e2e/manifests/kustomization.yaml) installs
//! deploy/components/warm-sandboxes (the Role: pods create/delete, pods/exec create+get) and sets `KUBECLAW_SANDBOX_WARM=true`, so a
//! passing first test also proves the RBAC, including `get` on pods/exec. Both sandboxes are granted `invoke sandbox:<name>`.
//!
//! A third sandbox, `box-warm-bg` (`approval: always`, allowlist `/usr/bin/setsid /bin/sleep /bin/ps`), checks that a BACKGROUND process does
//! not survive its call: `setsid sleep 300` (busybox's setsid forks when it is a group leader, which the executor's child is after its own
//! `setsid`) leaves a `sleep` in a new session that only the executor's subreaper sweep can kill, and the next call's `ps` must not list it.
//! No shell is needed. A `sleep` killed by the call timeout is checked on `box-warm` (its allowlist has `/bin/ps`: the next call's `ps` must not list it). A Drop guard deletes rows, scope rows, grants,
//! conversations and pods. The idle reap needs one idle window (60 s) plus one sweep tick (30 s), so this file is slow (about 3 minutes).
mod support;

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "warm-user";
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "warm-http";
const IMAGE: &str = "tool-sandbox-fixture:e2e";
const WARM: &str = "box-warm";
const FIRST: &str = "box-first";
const BG: &str = "box-warm-bg";
const TOOL: &str = "kubeclaw/sandbox_exec";
const RESET_NOTE: &str = "(a new sandbox was started; earlier files in /work are gone)";
const BUDGET: Duration = Duration::from_secs(60);
/// 60 s idle + one 30 s sweep tick, plus slack for the pod delete and a loaded node.
const REAP_BUDGET: Duration = Duration::from_secs(150);

struct Restore;

impl Restore {
    fn sweep(&self) {
        // Pods first: a row deleted before its pod would leave an orphan that only the 120 s orphan rule removes.
        if let Err(e) = kubectl(&["-n", NAMESPACE, "delete", "pods", "-l", "kubeclaw.io/warm=true", "--grace-period=0", "--force", "--wait=false", "--ignore-not-found"]) {
            eprintln!("warm_sandboxes cleanup of pods failed: {e:#}");
        }
        for sql in [
            format!("DELETE FROM warm_sandbox WHERE sandbox IN ('{WARM}', '{FIRST}', '{BG}')"),
            format!("DELETE FROM warm_sandbox_scope WHERE sandbox IN ('{WARM}', '{FIRST}', '{BG}')"),
            format!("DELETE FROM sandbox_manifest WHERE name IN ('{WARM}', '{FIRST}', '{BG}')"),
            format!("DELETE FROM role WHERE name LIKE 'e2e-fixture-sandbox:{WARM}-%' OR name LIKE 'e2e-fixture-sandbox:{FIRST}-%' OR name LIKE 'e2e-fixture-sandbox:{BG}-%'"),
            format!("DELETE FROM role_permission WHERE verb = 'invoke' AND resource IN ('sandbox:{WARM}', 'sandbox:{FIRST}', 'sandbox:{BG}')"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("warm_sandboxes cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        self.sweep();
    }
}

struct Env {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
    _restore: Restore,
    _serial: std::sync::MutexGuard<'static, ()>,
}

fn seed(name: &str, allow: &[&str], approval: &str, warm: &Value) -> Result<()> {
    let limits = json!({"timeout_seconds": 30, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262144, "work_mib": 256});
    let tag = psql_scalar(&format!(
        "INSERT INTO sandbox_manifest (name, image, description, commands, network, credentials, limits, approval, warm) \
         VALUES ('{name}', '{IMAGE}', 'e2e fixture warm sandbox', '{}'::jsonb, 'none', '{{}}', '{limits}'::jsonb, '{approval}', '{warm}'::jsonb)",
        json!({"mode": "allowlist", "allow": allow}),
    ))?;
    ensure!(tag == "INSERT 0 1", "seeding sandbox {name}: unexpected psql tag {tag:?}");
    Ok(())
}

impl Env {
    fn start() -> Result<Self> {
        ensure_control_plane()?;
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        let restore = Restore;
        restore.sweep();
        // A previous test's pods may still be terminating: wait until none is listed, so counts below start from zero.
        wait_until(
            "earlier warm pods to disappear",
            Duration::from_secs(60),
            Duration::from_secs(2),
            || Ok(if kubectl(&["-n", NAMESPACE, "get", "pods", "-l", "kubeclaw.io/warm=true", "-o", "name"])?.trim().is_empty() { Some(()) } else { None }),
            || "warm pods still listed".to_string(),
        )?;
        let credential = seed_e2e_fixture_with_capability(CHANNEL, USER, &[&format!("sandbox:{WARM}"), &format!("sandbox:{FIRST}"), &format!("sandbox:{BG}")], &[])?;
        seed(WARM, &["/bin/touch", "/bin/ls", "/bin/sleep", "/bin/ps"], "never", &json!({"idle_seconds": 60, "max_seconds": 600}))?;
        seed(BG, &["/usr/bin/setsid", "/bin/sleep", "/bin/ps"], "always", &json!({"idle_seconds": 300, "max_seconds": 600}))?;
        seed(FIRST, &["/bin/cat", "/bin/echo"], "first_use", &json!({"idle_seconds": 300, "max_seconds": 600}))?;
        let credential_file = write_temp_credential("warm-sandboxes", &credential);
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(&binary, &format!("http://127.0.0.1:{}", coord_pf.local_port), CHANNEL, &credential_file)?;
        Ok(Env { adapter, _coord_pf: coord_pf, _restore: restore, _serial: serial })
    }

    fn text(args: &Value) -> String {
        format!("CALL_TOOL:{TOOL}:{args}")
    }

    /// One call that no approval gate holds: the final text of the turn.
    fn run(&self, conv: &str, args: &Value) -> Result<String> {
        self.adapter.say(NATIVE_USER, conv, &Self::text(args), &unique("warm-key"))
    }

    fn prompts(&self) -> Result<Vec<String>> {
        Ok(self
            .adapter
            .unsolicited()?
            .iter()
            .filter_map(|e| e["text"].as_str())
            .filter(|t| t.starts_with("Approval needed:") && t.contains(&format!("the tool {TOOL} with these arguments:")))
            .map(str::to_string)
            .collect())
    }

    fn wait_prompt(&self, seen: usize, budget: Duration) -> Result<Option<String>> {
        let deadline = Instant::now() + budget;
        loop {
            if let Some(p) = self.prompts()?.into_iter().nth(seen) {
                return Ok(Some(p));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// One call that the approval gate holds: waits for its prompt, approves it, returns (prompt, final text).
    fn approved(&self, conv: &str, args: &Value) -> Result<(String, String)> {
        let seen = self.prompts()?.len();
        let h = self.adapter.say_in_background(NATIVE_USER, conv, &Self::text(args), &unique("warm-key"));
        let prompt = self.wait_prompt(seen, BUDGET)?.ok_or_else(|| anyhow!("no approval prompt for {args} within {BUDGET:?}"))?;
        let code = approval_prompt_code(&prompt);
        ensure!(code.len() == 6, "no code in the prompt: {prompt:?}");
        let (status, body) = self.adapter.say_raw(NATIVE_USER, conv, &format!("/approve {code}"), &unique("warm-key"))?;
        ensure!(status < 500, "/approve: HTTP {status}: {body}");
        ensure!(body.contains("Approved."), "approve reply: {body}");
        let text = h.join().map_err(|_| anyhow!("turn thread panicked"))??;
        Ok((prompt, text))
    }
}

fn call(sandbox: &str, argv: &[&str], stdin: Option<&str>, timeout_seconds: Option<u32>) -> Value {
    let mut v = json!({"sandbox": sandbox, "argv": argv});
    if let Some(s) = stdin {
        v["stdin"] = json!(s);
    }
    if let Some(t) = timeout_seconds {
        v["timeout_seconds"] = json!(t);
    }
    v
}

/// The live (not stopping) rows of a sandbox: (row id, pod name).
fn live_rows(sandbox: &str) -> Result<Vec<(String, String)>> {
    let out = psql_scalar(&format!(
        "SELECT coalesce(string_agg(id::text || ' ' || pod_name, E'\\n'), '') FROM warm_sandbox WHERE sandbox = '{sandbox}' AND state <> 'stopping'"
    ))?;
    Ok(out
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect())
}

/// Names of the warm pods that are not terminating (a pod from an earlier test may still be listed with a deletionTimestamp).
fn live_warm_pods(selector: &str) -> Result<Vec<String>> {
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "pods",
        "-l",
        selector,
        "-o",
        "jsonpath={range .items[*]}{.metadata.name}{\" \"}{.metadata.deletionTimestamp}{\"\\n\"}{end}",
    ])?;
    // `name` alone for a live pod, `name timestamp` for a terminating one.
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains(' '))
        .map(str::to_string)
        .collect())
}

fn warm_pods() -> Result<Vec<String>> {
    live_warm_pods("kubeclaw.io/warm=true")
}

/// The tool output lines of a reply: fake-llm answers a tool result with "tool result received: <content>", so the first line
/// carries that prefix in front of the command's first output line.
fn output_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().map(|l| l.strip_prefix("tool result received: ").unwrap_or(l).trim())
}

#[test]
fn files_persist_between_calls_a_timeout_kills_the_command_and_an_idle_pod_is_reaped_with_a_reset_note() -> Result<()> {
    let env = Env::start()?;
    let conv = unique("warm-conv");

    let first = env.run(&conv, &call(WARM, &["touch", "/work/x"], None, None))?;
    ensure!(!first.contains("exit ") && !first.contains("not enabled"), "touch failed (is the warm-sandboxes component installed?): {first:?}");
    ensure!(!first.contains(RESET_NOTE), "a first start has no reset note: {first:?}");
    let second = env.run(&conv, &call(WARM, &["ls", "/work"], None, None))?;
    ensure!(output_lines(&second).any(|l| l == "x"), "ls /work should show x, the file the previous call wrote: {second:?}");

    // Exactly one warm pod for the sandbox, labelled with its row id.
    let rows = live_rows(WARM)?;
    ensure!(rows.len() == 1, "expected one live warm row for {WARM}: {rows:?}");
    let (row_id, pod) = rows[0].clone();
    let by_row = live_warm_pods(&format!("kubeclaw.io/warm=true,kubeclaw.io/warm-id={row_id}"))?;
    ensure!(by_row == [pod.clone()], "expected exactly the pod {pod} for row {row_id}: {by_row:?}");
    let all = warm_pods()?;
    ensure!(all.len() == 1, "expected exactly one warm pod in the namespace: {all:?}");

    // A command killed by the call timeout (the executor gets about 3 s of 8): reported as timed out, never left running.
    let slow = env.run(&conv, &call(WARM, &["sleep", "30"], None, Some(8)))?;
    ensure!(slow.contains("timed out"), "sleep 30 under a short timeout should time out: {slow:?}");
    // ...and the killed command is not left in the pod: the next call's process list has no `sleep 30`.
    let ps = env.run(&conv, &call(WARM, &["ps"], None, None))?;
    ensure!(ps.contains("PID") && ps.contains("COMMAND"), "ps should print its header: {ps:?}");
    ensure!(!ps.contains("sleep 30"), "the timed-out sleep is still running: {ps:?}");

    // Idle past 60 s plus a sweep tick: the pod is gone; the next call starts a new one and says the files are gone.
    wait_until(
        "the idle warm pod to be reaped",
        REAP_BUDGET,
        Duration::from_secs(3),
        || Ok(if kubectl(&["-n", NAMESPACE, "get", "pod", &pod, "--ignore-not-found", "-o", "name"])?.trim().is_empty() { Some(()) } else { None }),
        || format!("pod {pod} still present; rows: {:?}", psql_scalar(&format!("SELECT state || ' ' || coalesce(stop_reason, '') FROM warm_sandbox WHERE id = '{row_id}'"))),
    )?;
    let again = env.run(&conv, &call(WARM, &["ls", "/work"], None, None))?;
    ensure!(again.contains(RESET_NOTE), "the call after the reap should carry the reset note: {again:?}");
    ensure!(!output_lines(&again).any(|l| l == "x"), "the new sandbox must not hold the old file: {again:?}");
    let fresh = live_rows(WARM)?;
    ensure!(fresh.len() == 1 && fresh[0].0 != row_id, "a new row should hold the new pod: {fresh:?} (old {row_id})");
    Ok(())
}

#[test]
fn first_use_approves_each_command_once_per_pod() -> Result<()> {
    let env = Env::start()?;
    let conv = unique("warm-conv");

    // The first `cat` parks for approval and shows the resolved path.
    let (prompt, one) = env.approved(&conv, &call(FIRST, &["cat"], Some("first-run"), None))?;
    ensure!(prompt.contains("/bin/cat") && prompt.contains(FIRST), "the prompt should name the sandbox and the resolved argv: {prompt:?}");
    ensure!(one.contains("first-run") && !one.contains("exit "), "cat should echo its stdin: {one:?}");

    // The second `cat` in the same conversation runs with no new prompt.
    let seen = env.prompts()?.len();
    let two = env.run(&conv, &call(FIRST, &["cat"], Some("second-run"), None))?;
    ensure!(two.contains("second-run") && !two.contains("exit "), "the second cat should run: {two:?}");
    ensure!(env.prompts()?.len() == seen, "the second cat must not prompt: {:?}", env.prompts()?);

    // A different command is gated again.
    let (p3, three) = env.approved(&conv, &call(FIRST, &["echo", "third-run"], None, None))?;
    ensure!(p3.contains("/bin/echo"), "the echo prompt should show its resolved path: {p3:?}");
    ensure!(three.contains("third-run"), "echo should run after approval: {three:?}");

    // One pod for the conversation served all three calls.
    let rows = live_rows(FIRST)?;
    ensure!(rows.len() == 1, "expected one live warm row for {FIRST}: {rows:?}");
    let approved = psql_scalar(&format!("SELECT array_to_string(approved_commands, ',') FROM warm_sandbox WHERE id = '{}'", rows[0].0)).context("approved_commands")?;
    ensure!(approved.contains("/bin/cat") && approved.contains("/bin/echo"), "the row should record the approved commands: {approved:?}");
    Ok(())
}

#[test]
fn a_background_process_does_not_survive_its_call() -> Result<()> {
    let env = Env::start()?;
    let conv = unique("warm-conv");
    // setsid must fork and return at once: a result that timed out or exited non-zero would mean the sleep was NOT backgrounded (it ran in the
    // foreground and was cut by the 8 s timeout), which would make the check below vacuous.
    let (_p, first) = env.approved(&conv, &call(BG, &["setsid", "sleep", "300"], None, Some(8)))?;
    ensure!(!first.contains("timed out") && !first.contains("exit "), "setsid did not background the sleep: {first:?}");
    let (_p, ps) = env.approved(&conv, &call(BG, &["ps"], None, None))?;
    ensure!(ps.contains("PID") && ps.contains("COMMAND"), "ps should print its header (is the pod's process table visible?): {ps:?}");
    ensure!(!ps.contains("refused") && !ps.contains("exit "), "ps did not run: {ps:?}");
    ensure!(!ps.contains("sleep 300"), "the background sleep survived the call that started it: {ps:?}");
    let rows = live_rows(BG)?;
    ensure!(rows.len() == 1, "both calls should have used one warm pod: {rows:?}");
    Ok(())
}
