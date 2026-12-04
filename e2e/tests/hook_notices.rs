// e2e/tests/hook_notices.rs
//
// Hook notices (docs/specs/2026-10-30-v2-hook-notices.md section 7): capability-echo, registered through the real admin
// `registry put capability` with `kubeclaw.on_tool_result` and `kubeclaw.on_turn_post` (and, for the task cases, through the seed CLI with
// `kubeclaw.on_task_complete`), answers its `notice-me` trigger with `_meta["kubeclaw/notice"]`. The coordinator queues the notice and its
// worker sends it as an ORIGIN_UNSOLICITED End on its next pass: read back from channel-http's `/unsolicited`. The worker's tick is the
// overlay's test-only KUBECLAW_HOOK_NOTICE_TICK_SECS (support::ticks; production 10 s); arrivals are polled, and every "nothing more
// arrives" check waits `ticks::hook_notice_settle()` (two whole ticks plus margin), never a hard-coded number of seconds.
//
// The capability is registered as `echo`, so every wire text reads `echo: echo noticed ...`. Tool-result and turn-post notices are driven by
// real turns (fake-llm `CALL_TOOL`). The offline-then-reconnect and conversation-delete cases use the task path: a task completing while the
// adapter process is stopped queues its notice with nobody to receive it (a turn notice is delivered by the next tick after the End, so a
// test cannot reliably catch the adapter offline in between). "A failing task" means the TASK result is an error (event status `failed`);
// echo's hook always acknowledges `ok`, and the hook-`isError` retry is pinned by the coordinator integration tests.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with the coordinator and capability-echo images rebuilt from this branch
// (`bash e2e/build-images.sh --load kubeclaw-e2e`), and must run with `--test-threads=1`.
mod support;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const ADMIN_PASSWORD: &str = "correct-horse-battery-hn-e2e";
const RES: &str = "kubeclaw.on_tool_result";
const POST: &str = "kubeclaw.on_turn_post";
const TASK_HOOK: &str = "kubeclaw.on_task_complete";
const USER: &str = "e2e-user";
const NOTICE_RES: &str = "echo: echo noticed a tool result";
const NOTICE_POST: &str = "echo: echo noticed a finished turn";
const NOTICE_TASK: &str = "echo: echo noticed a finished task";
/// Two whole worker ticks plus margin, derived from the overlay's knob: after this long a notice that was going to arrive has
/// arrived. Only for "nothing more arrives" checks; an arrival is polled (`wait_for_notice`).
fn settle() {
    std::thread::sleep(ticks::hook_notice_settle());
}

/// The cluster's coordinator runs the tick the waits above are derived from (else a "nothing arrived" check could pass unwaited).
fn ticks_configured() -> Result<()> {
    ticks::ensure_overlay_ticks()
}

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|p| p.into_inner())
}

fn temp_file(name: &str, contents: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("kubeclaw-e2e-hn-{name}-{}", std::process::id()));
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

/// `kubeclaw-admin <args> --file <body> --token <token>`; the temp file is removed afterwards.
fn put_manifest(binary: &std::path::Path, addr: &str, token: &str, args: &[&str], body: &Value) -> Result<()> {
    let file = temp_file("body", &body.to_string());
    let mut full: Vec<&str> = args.to_vec();
    full.extend(["--file", file.to_str().unwrap(), "--token", token]);
    let result = run_admin_cli(binary, addr, &full, None);
    let _ = std::fs::remove_file(&file);
    let (ok, _out, stderr) = result?;
    if !ok {
        bail!("kubeclaw-admin {args:?} failed: {stderr}");
    }
    Ok(())
}

fn admin_put(admin: &AdminSession, args: &[&str], body: &Value) -> Result<()> {
    put_manifest(&admin.binary, &admin.addr, &admin.token, args, body)
}

/// On drop, puts the shared `echo` registration back as it was before this file touched it. Owns what it needs (no borrow), so
/// `TaskEnv` can hold it from the moment of the snapshot.
struct RestoreEcho {
    binary: std::path::PathBuf,
    addr: String,
    token: String,
    /// `Some(None)` = confirmed absent (delete on drop); `Some(Some(m))` = put `m` back; `None` = the snapshot failed, restore nothing.
    original: Option<Option<Value>>,
}

fn snapshot_echo(admin: &AdminSession) -> Option<Option<Value>> {
    match admin.json(&["registry", "get", "capability", "--name", "echo"]) {
        Ok(mut v) => {
            if let Some(o) = v.as_object_mut() {
                o.remove("health"); // served, not part of the manifest
            }
            Some(Some(v))
        }
        Err(e) if format!("{e:#}").contains("not found:") => Some(None),
        Err(e) => {
            eprintln!("hook_notices: snapshot of echo's registration failed, it will not be restored: {e:#}");
            None
        }
    }
}

impl RestoreEcho {
    fn snapshot(admin: &AdminSession) -> Self {
        RestoreEcho {
            binary: admin.binary.clone(),
            addr: admin.addr.clone(),
            token: admin.token.clone(),
            original: snapshot_echo(admin),
        }
    }
}

impl Drop for RestoreEcho {
    fn drop(&mut self) {
        let result = match &self.original {
            None => return,
            Some(Some(m)) => put_manifest(&self.binary, &self.addr, &self.token, &["registry", "put", "capability"], m),
            Some(None) => run_admin_cli(
                &self.binary,
                &self.addr,
                &["registry", "delete", "capability", "--name", "echo", "--token", &self.token],
                None,
            )
            .map(|_| ()),
        };
        if let Err(e) = result {
            eprintln!("hook_notices: restoring echo's registration failed: {e:#}");
        }
    }
}

fn echo_ready() -> Result<()> {
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    Ok(())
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
    Ok((adapter, coord_pf))
}

/// echo declaring the two turn observer hooks, with the given `hook_config` (a PUT is a full replace).
fn echo_manifest(hook_config: Value) -> Value {
    json!({"name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"), "endpoint": ECHO_ENDPOINT,
           "credentials": [], "hooks": [RES, POST], "hook_config": hook_config})
}

/// Seeds an instance + user (granted `capability:echo`), registers echo through the real admin validation path, starts channel-http.
fn register(admin: &AdminSession, tag: &str, cfg: Value) -> Result<(ChannelHttpProcess, PortForward)> {
    let instance = format!("http-e2e-hn-{tag}");
    // The 20-per-hour limit counts rows, so a rerun inside the hour would inherit the previous run's rows.
    if let Err(e) = psql_scalar(&format!("DELETE FROM hook_notice WHERE channel_instance = '{instance}'")) {
        eprintln!("hook_notices: purging stale notice rows failed: {e:#}");
    }
    let credential = seed_e2e_fixture_with_capability(&instance, &format!("hn-{tag}-user"), &["capability:echo"], &[("echo", ECHO_ENDPOINT, &[RES, POST])])?;
    admin_put(admin, &["registry", "put", "capability"], &echo_manifest(cfg))?;
    start_adapter(&instance, &credential)
}

/// Waits until the registry serves `hook_config` for echo, so the next turn is known to read the new value (P12: a PUT is
/// not assumed to be visible before the next turn).
fn wait_for_hook_config(admin: &AdminSession, expected: &Value) -> Result<()> {
    wait_until(
        "echo's hook_config to read back as PUT",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || {
            let got = admin.json(&["registry", "get", "capability", "--name", "echo"])?;
            // `registry get` omits an empty hook_config (Null), which is the same registration as `{}`
            let empty = |v: &Value| v.is_null() || v.as_object().is_some_and(|o| o.is_empty());
            let same = &got["hook_config"] == expected || (empty(&got["hook_config"]) && empty(expected));
            Ok(same.then_some(()))
        },
        || format!("{:?}", admin.json(&["registry", "get", "capability", "--name", "echo"]).map(|v| v["hook_config"].clone())),
    )
}

fn audit_high_water() -> Result<i64> {
    psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?.parse().context("max(authz_audit.id)")
}
/// Rows after `hw` for resource `notice:echo` with this reason and verdict (verb invoke).
fn audit_count(hw: i64, reason: &str, verdict: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource = 'notice:echo' AND reason = '{reason}' \
         AND verdict = '{verdict}' AND verb = 'invoke'"
    ))?
    .parse()
    .context("audit count")
}

fn count_of(adapter: &ChannelHttpProcess, text: &str) -> Result<usize> {
    Ok(adapter.unsolicited()?.iter().filter(|e| e["text"].as_str() == Some(text)).count())
}

/// Waits until `/unsolicited` holds at least `n` Ends whose text is exactly `text`.
fn wait_for_notice(adapter: &ChannelHttpProcess, text: &str, n: usize) -> Result<()> {
    wait_until(
        &format!("{n} unsolicited End(s) reading {text:?}"),
        Duration::from_secs(120),
        ticks::TICK_POLL,
        || Ok((count_of(adapter, text)? >= n).then_some(())),
        || format!("{:?}", adapter.unsolicited().map(|v| v.iter().map(|e| e["text"].clone()).collect::<Vec<_>>())),
    )
}

fn rows_containing(conv: &str, needle: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.content::text LIKE '%{needle}%'"
    ))?
    .parse()
    .context("rows containing")
}

const CALL_NOTICE: &str = r#"CALL_TOOL:echo__echo:{"text":"please notice-me"}"#;

/// `on_tool_result`: a real turn whose tool result contains the trigger gets one unsolicited notice after its own End; the model and the
/// history never see it; one `notice_queued` audit row exists.
#[test]
fn an_on_tool_result_notice_reaches_the_conversation_once_and_never_the_model_or_history() -> Result<()> {
    let _s = serial();
    ensure_control_plane()?;
    ticks_configured()?;
    echo_ready()?;
    let admin = admin_session("hn-admin-res", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf) = register(&admin, "res", json!({RES: {"include_content": true}}))?;
    let hw = audit_high_water()?;
    let conv = unique("hn-conv");

    let done = adapter.say_done(USER, &conv, CALL_NOTICE, &unique("k"))?;
    assert!(!done["text"].as_str().unwrap_or_default().contains("noticed"), "the notice is not part of the turn's own End: {done}");
    wait_for_notice(&adapter, NOTICE_RES, 1)?;
    settle();
    assert_eq!(count_of(&adapter, NOTICE_RES)?, 1, "delivered once");
    // positive control: the query does find this conversation's real rows (the user's message holds the trigger)
    assert!(rows_containing(&conv, "notice-me")? >= 1, "rows_containing finds the user's own message");
    assert_eq!(rows_containing(&conv, "echo noticed")?, 0, "the notice is in no message row");
    assert_eq!(audit_count(hw, "notice_queued", "allow")?, 1);

    // positive control for the absence claim above: a turn whose tool result has no trigger queues nothing
    let quiet = adapter.say_done(USER, &unique("hn-conv"), r#"CALL_TOOL:echo__echo:{"text":"plain"}"#, &unique("k"))?;
    assert!(quiet["text"].is_string());
    settle();
    assert_eq!(count_of(&adapter, NOTICE_RES)?, 1, "no second notice");
    assert_eq!(audit_count(hw, "notice_queued", "allow")?, 1);
    Ok(())
}

/// `on_turn_post` with `include_text`: the user's text is the trigger. Without `include_text` echo is sent no text and cannot notify.
#[test]
fn an_on_turn_post_notice_is_delivered_only_when_the_hook_received_the_text() -> Result<()> {
    let _s = serial();
    ensure_control_plane()?;
    ticks_configured()?;
    echo_ready()?;
    let admin = admin_session("hn-admin-post", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf) = register(&admin, "post", json!({POST: {"include_text": true}}))?;
    adapter.say_done(USER, &unique("hn-conv"), "hello notice-me", &unique("k"))?;
    wait_for_notice(&adapter, NOTICE_POST, 1)?;

    admin_put(&admin, &["registry", "put", "capability"], &echo_manifest(json!({})))?;
    wait_for_hook_config(&admin, &json!({}))?;
    let conv = unique("hn-conv");
    adapter.say_done(USER, &conv, "hello notice-me again", &unique("k"))?;
    // positive control: the second turn ran and stored the trigger text, so the missing notice is not a missing turn
    assert!(rows_containing(&conv, "notice-me again")? >= 1, "the second turn ran");
    settle();
    assert_eq!(count_of(&adapter, NOTICE_POST)?, 1, "without include_text there is no text to match, so no second notice");
    Ok(())
}

/// 21 triggering turns for one user: 20 notices are delivered, one `notice_rate_limited` deny audit row exists.
#[test]
fn twenty_one_triggering_turns_deliver_twenty_notices_and_audit_one_refusal() -> Result<()> {
    let _s = serial();
    ensure_control_plane()?;
    ticks_configured()?;
    echo_ready()?;
    let admin = admin_session("hn-admin-rate", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin);
    let (adapter, _pf) = register(&admin, "rate", json!({RES: {"include_content": true}}))?;
    let hw = audit_high_water()?;
    for _ in 0..21 {
        adapter.say_done(USER, &unique("hn-conv"), CALL_NOTICE, &unique("k"))?;
    }
    wait_for_notice(&adapter, NOTICE_RES, 20)?;
    settle();
    assert_eq!(count_of(&adapter, NOTICE_RES)?, 20, "the 21st was dropped");
    assert_eq!(audit_count(hw, "notice_queued", "allow")?, 20);
    assert_eq!(audit_count(hw, "notice_rate_limited", "deny")?, 1);
    Ok(())
}

// ---------- the task path ----------

const CHANNEL: &str = "hn-task-http";
const TASK_USER: &str = "hn-task-user";
const TASK_ADMIN: &str = "hn-task-admin";

/// A channel-http adapter on `CHANNEL`, a user granted `capability:echo`, echo registered with `kubeclaw.on_task_complete` and
/// `uses.tasks`, and a `svc:echo` token to play the capability's background worker (as `task_complete_hook.rs` does).
struct TaskEnv {
    adapter: Option<ChannelHttpProcess>,
    /// Declared before `admin`: fields drop in order, and the restore needs admin's port-forward still alive.
    _restore: RestoreEcho,
    admin: AdminSession,
    svc_echo: String,
    broker_pf: PortForward,
    coord_pf: PortForward,
    credential_file: std::path::PathBuf,
    binary: std::path::PathBuf,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl TaskEnv {
    fn sweep(&self) {
        for sql in [
            "DELETE FROM task WHERE capability = 'echo' AND external_id LIKE 'hn-%'".to_string(),
            format!("DELETE FROM hook_notice WHERE channel_instance = '{CHANNEL}'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("hook_notices cleanup failed ({sql}): {e:#}");
            }
        }
    }

    fn new() -> Result<TaskEnv> {
        let serial = serial();
        ensure_control_plane()?;
        ticks_configured()?;
        let _ring = shared_ring();
        let admin = admin_session(TASK_ADMIN, ADMIN_PASSWORD)?;
        background_jobs_configured(&admin)?;
        let _ = kubectl(&["-n", NAMESPACE, "scale", "deployment/capability-echo", "--replicas=1"]);
        echo_ready()?;
        let restore = RestoreEcho::snapshot(&admin); // before the seed CLI changes echo, so any later `?` still restores it
        // The registration goes through the seed CLI BEFORE the test (never SQL-seeded into a running pod).
        let credential = seed_e2e_fixture_with_capability_and(
            CHANNEL,
            TASK_USER,
            &["capability:echo"],
            &[("echo", ECHO_ENDPOINT, &[TASK_HOOK])],
            &["--capability-uses", r#"echo:{"tasks":true}"#],
        )?;
        // The task cases start tasks through turns that need echo's tools; a breaker left open by an earlier file would hide them.
        ticks::wait_capability_reachable(&admin, "echo")?;
        let credential_file = write_temp_credential("hn-task", &credential);
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(&binary, &format!("http://127.0.0.1:{}", coord_pf.local_port), CHANNEL, &credential_file)?;
        let svc_echo = mint_service_token(&admin, "echo")?;
        let env = TaskEnv {
            adapter: Some(adapter),
            _restore: restore,
            admin,
            svc_echo,
            broker_pf: PortForward::start("broker", 8443)?,
            coord_pf,
            credential_file,
            binary,
            _serial: serial,
        };
        env.sweep();
        Ok(env)
    }

    fn adapter(&self) -> Result<&ChannelHttpProcess> {
        self.adapter.as_ref().ok_or_else(|| anyhow!("the adapter is stopped in this test"))
    }

    fn stop_adapter(&mut self) {
        self.adapter = None; // Drop kills the process
        // Give the coordinator time to see the stream close (there is no admin surface for "has a session"), so the worker
        // cannot hand the notice to a session that is already dead and mark it sent.
        std::thread::sleep(Duration::from_secs(3));
    }

    fn restart_adapter(&mut self) -> Result<()> {
        self.adapter = None;
        self.adapter = Some(ChannelHttpProcess::start(
            &self.binary,
            &format!("http://127.0.0.1:{}", self.coord_pf.local_port),
            CHANNEL,
            &self.credential_file,
        )?);
        Ok(())
    }

    /// One model turn calling `echo__slow_task` (a capability task) in a fresh conversation; the description carries the trigger.
    fn start_task(&self, ext: &str) -> Result<()> {
        let reply = self.adapter()?.say(
            USER,
            &unique("hn-conv"),
            &format!("CALL_TOOL:echo__slow_task:{{\"external_id\":\"{ext}\",\"deadline_seconds\":3600,\"description\":\"scan notice-me\"}}"),
            &unique("hn-key"),
        )?;
        let id = psql_scalar(&format!("SELECT id FROM task WHERE capability = 'echo' AND external_id = '{ext}'"))?;
        ensure!(!id.is_empty() && reply.contains(&format!("task {id} started")), "no task started for {ext}: {reply}");
        Ok(())
    }

    /// The capability's worker reporting the task finished (202 after the durable write).
    fn complete(&self, ext: &str, text: &str, is_error: bool) -> Result<()> {
        let (status, body) = gateway_post_via_broker(
            self.broker_pf.local_port,
            &format!("/v1/tasks/{ext}/complete"),
            &self.svc_echo,
            &json!({"content": [{"type": "text", "text": text}], "isError": is_error}),
        )?;
        ensure!(status == 202, "complete {ext}: {status} {body}");
        Ok(())
    }

    fn notice_rows(&self, filter: &str) -> Result<i64> {
        psql_scalar(&format!("SELECT count(*) FROM hook_notice WHERE channel_instance = '{CHANNEL}' AND {filter}"))?
            .parse()
            .context("hook_notice count")
    }
}

impl Drop for TaskEnv {
    fn drop(&mut self) {
        self.adapter = None;
        self.sweep();
    }
}

/// A task that completes and a task whose own result is an error each notify the task's conversation.
#[test]
fn a_completed_and_a_failed_task_each_deliver_the_notice() -> Result<()> {
    let env = TaskEnv::new()?;
    let (ok, bad) = (unique("hn-ok"), unique("hn-bad"));
    env.start_task(&ok)?;
    env.start_task(&bad)?;
    env.complete(&ok, "done", false)?;
    env.complete(&bad, "boom", true)?;
    wait_for_notice(env.adapter()?, NOTICE_TASK, 2)?;
    settle();
    assert_eq!(count_of(env.adapter()?, NOTICE_TASK)?, 2, "one per event, no repeats");
    assert_eq!(env.notice_rows("hook = 'kubeclaw/on_task_complete' AND dedupe_key LIKE 'event:%' AND sent_at IS NOT NULL")?, 2);
    Ok(())
}

/// The adapter is down when the task completes: the notice waits and arrives exactly once after the adapter reattaches.
#[test]
fn a_notice_queued_while_the_adapter_is_offline_arrives_once_after_it_reattaches() -> Result<()> {
    let mut env = TaskEnv::new()?;
    let ext = unique("hn-off");
    env.start_task(&ext)?;
    env.stop_adapter();
    env.complete(&ext, "done", false)?;
    wait_until(
        "the queued notice row",
        Duration::from_secs(60),
        ticks::SLOW_POLL,
        || Ok((env.notice_rows("sent_at IS NULL")? == 1).then_some(())),
        || format!("unsent rows: {:?}", env.notice_rows("sent_at IS NULL")),
    )?;
    settle();
    assert_eq!(env.notice_rows("sent_at IS NULL")?, 1, "nothing is sent while no adapter is attached");
    env.restart_adapter()?;
    wait_for_notice(env.adapter()?, NOTICE_TASK, 1)?;
    settle();
    assert_eq!(count_of(env.adapter()?, NOTICE_TASK)?, 1, "exactly once");
    assert_eq!(env.notice_rows("sent_at IS NOT NULL")?, 1);
    Ok(())
}

/// Erasing the conversation removes a pending notice: nothing arrives afterwards (a fresh task's notice still does).
#[test]
fn deleting_the_conversation_removes_a_pending_notice() -> Result<()> {
    let mut env = TaskEnv::new()?;
    let ext = unique("hn-del");
    env.start_task(&ext)?;
    env.stop_adapter();
    env.complete(&ext, "done", false)?;
    wait_until(
        "the queued notice row",
        Duration::from_secs(60),
        ticks::SLOW_POLL,
        || Ok((env.notice_rows("sent_at IS NULL")? == 1).then_some(())),
        || format!("unsent rows: {:?}", env.notice_rows("sent_at IS NULL")),
    )?;
    let id = psql_scalar(&format!("SELECT id FROM conversation WHERE channel_instance_id = '{CHANNEL}'"))?;
    ensure!(!id.is_empty() && !id.contains('\n'), "exactly one conversation expected, got {id:?}");
    let (ok, _out, err) = run_admin_cli(&env.admin.binary, &env.admin.addr, &["conversation", "rm", &id, "--token", &env.admin.token], None)?;
    ensure!(ok, "conversation rm failed: {err}");
    assert_eq!(env.notice_rows("true")?, 0, "the erase deleted the pending notice");
    env.restart_adapter()?;

    // A task in a new conversation still notifies. Its arrival is the positive control AND the clock for the absence check: it
    // proves the reattached adapter has a live session and a pass has run since, and one pass sends every due row of a live
    // instance, so an erased notice that was still deliverable would arrive in that pass or earlier. One settle (two more whole
    // ticks) then covers a late one; exactly one notice in total means the erased conversation got nothing.
    let ext2 = unique("hn-del2");
    env.start_task(&ext2)?;
    env.complete(&ext2, "done", false)?;
    wait_for_notice(env.adapter()?, NOTICE_TASK, 1)?;
    settle();
    assert_eq!(count_of(env.adapter()?, NOTICE_TASK)?, 1, "nothing arrives for the erased conversation, only the new one's notice");
    assert_eq!(env.notice_rows("sent_at IS NOT NULL")?, 1, "the one notice sent is the new conversation's row (the erased row is gone)");
    assert_eq!(env.notice_rows("true")?, 1, "no row for the erased conversation came back");
    Ok(())
}
