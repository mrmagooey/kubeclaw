// e2e/tests/task_complete_hook.rs
//
// `kubeclaw.on_task_complete` end to end (docs/specs/2026-10-28-v2-task-complete-hook.md section 6.3): capability-echo declares the hook
// (with identity_claims email+username), records what it is told and returns it through the model-visible `task_complete_events`
// tool. Tasks are started by a model turn through channel-http and finished by the test playing the capability's background worker
// with a CLI-minted `svc:echo` token (as background_tasks.rs does); a tool-slow Job covers the Job source. The reference vehicle
// only proves the INTERFACE: it sends nothing anywhere.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with capability-echo and tool-slow rebuilt from this branch; `--test-threads=1`.
mod support;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());
static RESTART: std::sync::OnceLock<std::result::Result<(), String>> = std::sync::OnceLock::new();

const USER: &str = "tcomp-user";
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "tcomp-http";
const ADMIN: &str = "tcomp-admin";
const ADMIN_PW: &str = "tcomp-admin-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const SLOW_IMAGE: &str = "tool-slow:e2e";
const BUDGET: Duration = Duration::from_secs(120);
const HOOK: &str = "kubeclaw.on_task_complete";

fn wait_for<T>(what: &str, describe: impl Fn() -> String, probe: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    wait_until(what, BUDGET, ticks::SLOW_POLL, probe, describe)
}

/// What this suite changed on the shared cluster, undone pass or fail: its tasks, outbox rows and conversations, echo2, and echo's
/// registration (restored from the snapshot taken before seeding), and the echo deployment's replica count.
struct Cleanup {
    echo_snapshot: Option<String>,
}

impl Cleanup {
    fn sweep(&self) {
        let _ = kubectl(&["-n", NAMESPACE, "scale", "deployment/capability-echo", "--replicas=1"]);
        for sql in [
            "DELETE FROM task WHERE external_id LIKE 'tc-%' OR (source = 'job' AND capability = 'slow')".to_string(),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            "DELETE FROM capability_manifest WHERE name = 'echo2'".to_string(),
            format!("UPDATE \"user\" SET status = 'active' WHERE username = '{USER}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("task_complete_hook cleanup failed ({sql}): {e:#}");
            }
        }
        if let Some(sql) = &self.echo_snapshot {
            if let Err(e) = psql_scalar(sql) {
                eprintln!("task_complete_hook: restoring echo failed: {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.sweep();
    }
}

/// The SQL that puts echo's registration back as it is now (or deletes it if absent).
fn echo_restore_sql() -> Result<Option<String>> {
    let row = psql_scalar("SELECT hooks::text || '|' || coalesce(identity_claims::text, '') || '|' || uses::text || '|' || hook_config::text FROM capability_manifest WHERE name = 'echo'")?;
    if row.is_empty() {
        return Ok(Some("DELETE FROM capability_manifest WHERE name = 'echo'".to_string()));
    }
    let parts: Vec<&str> = row.splitn(4, '|').collect();
    ensure!(parts.len() == 4, "unexpected snapshot {row}");
    let claims = if parts[1].is_empty() { "NULL".to_string() } else { format!("'{}'::jsonb", parts[1].replace('\'', "''")) };
    Ok(Some(format!(
        "UPDATE capability_manifest SET hooks = '{}', identity_claims = {claims}, uses = '{}'::jsonb, hook_config = '{}'::jsonb WHERE name = 'echo'",
        parts[0].replace('\'', "''"), parts[2].replace('\'', "''"), parts[3].replace('\'', "''")
    )))
}

struct Env {
    adapter: Option<ChannelHttpProcess>,
    admin: AdminSession,
    svc_echo: String,
    broker_pf: PortForward,
    coord_pf: PortForward,
    credential_file: std::path::PathBuf,
    binary: std::path::PathBuf,
    _cleanup: Cleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
}

fn env() -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?; // every cluster test starts here
    ticks::ensure_overlay_ticks()?; // the waits here are derived from the overlay's tick knobs
    let _ring = shared_ring();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    background_jobs_configured(&admin)?;
    // Self-heal a run killed mid-retry-test (replicas=0) before waiting for Ready.
    let _ = kubectl(&["-n", NAMESPACE, "scale", "deployment/capability-echo", "--replicas=1"]);
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready (image rebuilt from this branch? manifest applied?)");
    }
    // echo's in-memory event log persists across tests and reruns: start each process with an empty one.
    let restart = RESTART.get_or_init(|| {
        (|| -> Result<()> {
            kubectl(&["-n", NAMESPACE, "rollout", "restart", "deployment/capability-echo"])?;
            kubectl(&["-n", NAMESPACE, "rollout", "status", "deployment/capability-echo", "--timeout=180s"])?;
            Ok(())
        })()
        .map_err(|e| format!("{e:#}"))
    });
    if let Err(e) = restart {
        bail!("HARNESS_BROKEN: echo restart failed earlier: {e}");
    }
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: capability-echo not Ready after the restart");
    }
    let cleanup = Cleanup { echo_snapshot: echo_restore_sql()? };
    cleanup.sweep();
    // The notifier is registered through the seed CLI BEFORE the test (never SQL-seeded into a running pod): echo declares the hook with
    // email+username claims and a grant for the user; echo2 declares it with NO grant; tool `slow` is a background Job tool.
    let credential = seed_e2e_fixture_with_capability_and(
        CHANNEL,
        USER,
        &["capability:echo", "tool:slow", "tool:kubeclaw/cancel_task"],
        &[("echo", ECHO_ENDPOINT, &[HOOK]), ("echo2", ECHO_ENDPOINT, &[HOOK])],
        &[
            "--capability-uses", r#"echo:{"tasks":true}"#,
            "--capability-identity-claims", r#"echo:{"email":true,"username":true}"#,
            "--register-tool", &format!("slow:{SLOW_IMAGE}:"),
            "--tool-background", "slow:300",
        ],
    )?;
    let credential_file = write_temp_credential("tcomp", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(&binary, &format!("http://127.0.0.1:{}", coord_pf.local_port), CHANNEL, &credential_file)?;
    let svc_echo = mint_service_token(&admin, "echo")?;
    // The once-per-process rollout restart above (or a killed retry test) can leave echo `unreachable` at the overlay's probe
    // interval; every test here starts a task through a turn that needs echo's tools.
    ticks::wait_capability_reachable(&admin, "echo")?;
    Ok(Env { adapter: Some(adapter), admin, svc_echo, broker_pf: PortForward::start("broker", 8443)?, coord_pf, credential_file, binary, _cleanup: cleanup, _serial: serial })
}

impl Env {
    fn adapter(&self) -> Result<&ChannelHttpProcess> {
        self.adapter.as_ref().ok_or_else(|| anyhow!("the adapter is stopped in this test"))
    }

    fn restart_adapter(&mut self) -> Result<()> {
        self.adapter = None;
        self.adapter = Some(ChannelHttpProcess::start(&self.binary, &format!("http://127.0.0.1:{}", self.coord_pf.local_port), CHANNEL, &self.credential_file)?);
        Ok(())
    }

    /// One model turn calling `echo__slow_task` (a capability task); returns the task id from the row.
    fn start_task(&self, ext: &str, deadline_seconds: u64) -> Result<String> {
        self.start_task_described(ext, deadline_seconds, "e2e scan")
    }

    /// As `start_task` with the given description (echo's hook returns a notice when the text contains `notice-me`).
    fn start_task_described(&self, ext: &str, deadline_seconds: u64, description: &str) -> Result<String> {
        let reply = self.adapter()?.say(
            NATIVE_USER, &unique("tc-conv"),
            &format!("CALL_TOOL:echo__slow_task:{{\"external_id\":\"{ext}\",\"deadline_seconds\":{deadline_seconds},\"description\":\"{description}\"}}"),
            &unique("tc-key"),
        )?;
        let id = psql_scalar(&format!("SELECT id FROM task WHERE capability = 'echo' AND external_id = '{ext}'"))?;
        ensure!(!id.is_empty() && reply.contains(&format!("task {id} started")), "no task started for {ext}: {reply}");
        Ok(id)
    }

    /// The capability's worker reporting the task finished (202 after the durable write).
    fn complete(&self, ext: &str, text: &str, is_error: bool) -> Result<()> {
        let (status, body) = gateway_post_via_broker(
            self.broker_pf.local_port, &format!("/v1/tasks/{ext}/complete"), &self.svc_echo,
            &json!({"content": [{"type": "text", "text": text}], "isError": is_error}),
        )?;
        ensure!(status == 202, "complete {ext}: {status} {body}");
        Ok(())
    }

    /// The capability cancelling its own task through the gateway, with an optional reason.
    fn cancel_as_capability(&self, ext: &str, reason: Option<&str>) -> Result<(u16, String)> {
        let body = match reason {
            Some(r) => json!({ "reason": r }),
            None => json!({}),
        };
        gateway_post_via_broker(self.broker_pf.local_port, &format!("/v1/tasks/{ext}/cancel"), &self.svc_echo, &body)
    }

    /// What echo has been told so far, read through a normal user turn calling `echo__task_complete_events`.
    fn events(&self) -> Result<Vec<Value>> {
        let text = self.adapter()?.say(NATIVE_USER, &unique("tc-conv"), "CALL_TOOL:echo__task_complete_events:{}", &unique("tc-key"))?;
        let (a, b) = (text.find('[').context("no '[' in the tool output")?, text.rfind(']').context("no ']'")?);
        serde_json::from_str(&text[a..=b]).with_context(|| format!("tool output was not a JSON array: {text}"))
    }

    fn event_for(&self, task_id: &str) -> Result<Option<Value>> {
        Ok(self.events()?.into_iter().find(|e| e["task_id"] == task_id))
    }

    /// Waits for the outbox row to be delivered (a DB poll, cheap), then reads echo's record ONCE through a model turn.
    fn wait_event(&self, task_id: &str) -> Result<Value> {
        wait_for(&format!("echo to be told about task {task_id}"), || self.describe(task_id), || {
            Ok((self.outbox(task_id, "echo", "delivered_at IS NOT NULL")? == "true").then_some(()))
        })?;
        self.event_for(task_id)?.ok_or_else(|| anyhow!("outbox says delivered but echo has no record of task {task_id}"))
    }

    fn describe(&self, task_id: &str) -> String {
        psql_scalar(&format!(
            "SELECT coalesce(string_agg(capability || ':' || attempts || ':' || coalesce(last_error, '-') || ':' || (delivered_at IS NOT NULL) || ':' || (gave_up_at IS NOT NULL), ' | '), '(no outbox rows)') FROM task_event_outbox WHERE task_id = '{task_id}'"
        )).unwrap_or_else(|e| format!("(unreadable: {e:#})"))
    }

    fn outbox(&self, task_id: &str, capability: &str, column: &str) -> Result<String> {
        psql_scalar(&format!("SELECT coalesce(({column})::text, '') FROM task_event_outbox WHERE task_id = '{task_id}' AND capability = '{capability}'"))
    }

    fn user_id(&self) -> Result<String> {
        psql_scalar(&format!("SELECT id FROM \"user\" WHERE username = '{USER}'"))
    }
}

#[test]
fn a_background_job_completes_and_echo_is_told_once_with_the_id_the_model_saw() -> Result<()> {
    let env = env()?;
    let reply = env.adapter()?.say(NATIVE_USER, &unique("tc-conv"), r#"CALL_TOOL:slow:{"seconds":3,"echo":"hello"}"#, &unique("tc-key"))?;
    let id = reply.split("task ").nth(1).and_then(|r| r.split_whitespace().next()).context("no task id in the started text")?.to_string();
    ensure!(reply.contains(&format!("task {id} started: background tool slow")), "{reply}");
    let e = env.wait_event(&id)?;
    assert_eq!(e["status"], "completed");
    assert_eq!(e["task_id"].as_str(), Some(id.as_str()), "the id in `task <id> started` is the payload's task_id");
    assert_eq!(e["principal"].as_str(), Some(env.user_id()?.as_str()));
    assert_eq!((e["origin_capability"].as_str(), e["origin_tool"].is_null()), (Some("slow"), true), "a Job: the TOOL name, no origin tool");
    assert_eq!(e["purpose"], "task_event");
    assert_eq!(e["token_principal"], e["principal"], "the token's sub is the task's principal");
    let keys: Vec<&str> = e["payload_keys"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    let expected = ["event", "event_id", "occurred_at", "task_id", "principal", "status", "origin_capability", "origin_tool", "channel_instance", "created_at", "ended_at", "progress_note", "description"];
    let (mut got, mut want) = (keys.clone(), expected.to_vec());
    got.sort_unstable();
    want.sort_unstable();
    assert_eq!(got, want, "the 13 payload keys, no result, no conversation_ref");
    assert!(!keys.contains(&"result") && !keys.contains(&"conversation_ref"), "{keys:?}");
    let same = env.events()?.iter().filter(|x| x["task_id"] == id.as_str()).count();
    assert_eq!(same, 1, "told exactly once");
    let audit = psql_scalar(&format!("SELECT reason FROM authz_audit WHERE via = 'task_event' AND resource = 'capability:echo' AND reason LIKE '%task={id} %'"))?;
    assert!(audit.contains("outcome=delivered") && audit.contains("result_included=false"), "{audit}");
    Ok(())
}

#[test]
fn capability_tasks_report_completed_failed_and_timed_out() -> Result<()> {
    let env = env()?;
    let (ok_ext, bad_ext, late_ext) = (unique("tc-ok"), unique("tc-bad"), unique("tc-late"));
    let ok = env.start_task(&ok_ext, 3600)?;
    let bad = env.start_task(&bad_ext, 3600)?;
    let late = env.start_task(&late_ext, 2)?; // nobody completes this one: the sweeper times it out
    env.complete(&ok_ext, "done", false)?;
    env.complete(&bad_ext, "boom", true)?;
    let (e_ok, e_bad, e_late) = (env.wait_event(&ok)?, env.wait_event(&bad)?, env.wait_event(&late)?);
    assert_eq!(e_ok["status"], "completed");
    assert_eq!(e_bad["status"], "failed");
    assert_eq!(e_late["status"], "timed_out", "the sweeper's CTE wrote this event");
    assert_eq!(e_ok["origin_capability"], "echo");
    assert_eq!(e_ok["origin_tool"], "slow_task", "the raw capability tool that started it");
    assert!(e_ok["result_chars"].is_null(), "no include_result by default: {e_ok}");
    Ok(())
}

#[test]
fn a_cancelled_task_is_told_to_a_notifier_with_the_end_reason_and_the_actor() -> Result<()> {
    let env = env()?;
    let (a_ext, b_ext) = (unique("tc-cancel"), unique("tc-control"));
    let a = env.start_task(&a_ext, 3600)?;
    let b = env.start_task(&b_ext, 3600)?;
    env.admin.json(&["task", "cancel", &a])?;
    ensure!(psql_scalar(&format!("SELECT status FROM task WHERE id = '{a}'"))? == "cancelled", "the cancel did not take");
    env.complete(&b_ext, "done", false)?;
    let e = env.wait_event(&a)?;
    assert_eq!(e["status"], "cancelled");
    assert_eq!(e["end_reason"], "cancelled");
    assert_eq!(e["actor"], "operator", "an admin cancel is an operator act: {e}");
    let keys: Vec<&str> = e["payload_keys"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(keys.contains(&"end_reason") && keys.contains(&"actor"), "{keys:?}");
    assert!(!keys.contains(&"result") && !keys.contains(&"cancel_note") && !keys.contains(&"cancelled_by"), "{keys:?}");
    assert!(e["result_chars"].is_null(), "a cancel carries no result: {e}");
    let told = env.events()?.iter().filter(|x| x["task_id"] == a.as_str()).count();
    assert_eq!(told, 1, "told exactly once");
    assert_eq!(env.outbox(&a, "echo", "status")?, "cancelled");
    assert_eq!(env.outbox(&a, "echo", "delivered_at IS NOT NULL")?, "true");
    let control = env.wait_event(&b)?; // the completed control: neither key
    assert_eq!(control["status"], "completed");
    let control_keys: Vec<&str> = control["payload_keys"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(!control_keys.contains(&"end_reason") && !control_keys.contains(&"actor"), "{control_keys:?}");
    Ok(())
}

#[test]
fn a_self_cancel_and_a_conversation_delete_are_told_to_a_notifier() -> Result<()> {
    let env = env()?;
    // Separate conversations (start_task opens a new one each time), so the follow-up turns cannot overlap.
    let (s_ext, c_ext, n_ext) = (unique("tc-self"), unique("tc-convdel"), unique("tc-notice"));
    let s = env.start_task(&s_ext, 3600)?;
    // `notice-me` makes echo's hook return a notice, so a skipped notice is observable; `n` is the positive control.
    let c = env.start_task_described(&c_ext, 3600, "notice-me conversation delete")?;
    let n = env.start_task_described(&n_ext, 3600, "notice-me operator cancel")?;
    let (status, body) = env.cancel_as_capability(&s_ext, Some("no longer needed"))?;
    ensure!(status == 200 || status == 202, "self-cancel {s_ext}: {status} {body}");
    let e = env.wait_event(&s)?;
    assert_eq!((e["status"].as_str(), e["end_reason"].as_str(), e["actor"].as_str()), (Some("cancelled"), Some("cancelled"), Some("capability")), "{e}");
    // The notifier without the grant is given up, as for a completion.
    wait_for("echo2's row for the self-cancel to be given up", || env.describe(&s), || {
        Ok((env.outbox(&s, "echo2", "gave_up_at IS NOT NULL")? == "true").then_some(()))
    })?;
    assert_eq!(env.outbox(&s, "echo2", "last_error")?, "not_authorized");
    let audit = psql_scalar(&format!("SELECT reason FROM authz_audit WHERE via = 'task_event' AND resource = 'capability:echo2' AND reason LIKE '%task={s} %'"))?;
    assert!(audit.contains("outcome=skipped:not_authorized"), "{audit}");

    // Deleting the conversation cancels the running task through the trigger, which writes the event rows.
    let conv = psql_scalar(&format!("SELECT conversation_id FROM task WHERE id = '{c}'"))?;
    ensure!(!conv.is_empty(), "task {c} has no conversation");
    psql_scalar(&format!("DELETE FROM conversation WHERE id = '{conv}'"))?;
    ensure!(psql_scalar(&format!("SELECT status FROM task WHERE id = '{c}'"))? == "cancelled", "the conversation delete did not cancel the task");
    let e = env.wait_event(&c)?;
    assert_eq!((e["status"].as_str(), e["end_reason"].as_str(), e["actor"].as_str()), (Some("cancelled"), Some("conversation_deleted"), Some("user")), "{e}");
    // Positive control: an operator cancel of a `notice-me` task does queue its notice.
    env.admin.json(&["task", "cancel", &n])?;
    env.wait_event(&n)?;
    let n_event = env.outbox(&n, "echo", "event_id")?;
    ensure!(!n_event.is_empty(), "no outbox event id for {n}");
    wait_for("the operator cancel's hook notice to be queued", || env.describe(&n), || {
        Ok((psql_scalar(&format!("SELECT count(*) FROM hook_notice WHERE dedupe_key = 'event:{n_event}:echo'"))? == "1").then_some(()))
    })?;
    let event_id = env.outbox(&c, "echo", "event_id")?;
    assert!(!event_id.is_empty());
    assert_eq!(
        psql_scalar(&format!("SELECT count(*) FROM hook_notice WHERE dedupe_key = 'event:{event_id}:echo'"))?, "0",
        "a conversation-deleted cancel queues no hook notice"
    );
    Ok(())
}

#[test]
fn a_capability_without_the_grant_is_skipped_and_audited_while_the_granted_one_is_told() -> Result<()> {
    let env = env()?;
    let ext = unique("tc-grant");
    let id = env.start_task(&ext, 3600)?;
    env.complete(&ext, "done", false)?;
    env.wait_event(&id)?; // echo (granted) is told
    wait_for("echo2's row to be given up", || env.describe(&id), || {
        Ok((env.outbox(&id, "echo2", "gave_up_at IS NOT NULL")? == "true").then_some(()))
    })?;
    assert_eq!(env.outbox(&id, "echo2", "last_error")?, "not_authorized");
    assert_eq!(env.outbox(&id, "echo2", "attempts")?, "0", "never called");
    let audit = psql_scalar(&format!("SELECT reason FROM authz_audit WHERE via = 'task_event' AND resource = 'capability:echo2' AND reason LIKE '%task={id} %'"))?;
    assert!(audit.contains("outcome=skipped:not_authorized"), "{audit}");
    Ok(())
}

#[test]
fn an_unverified_channel_delivers_the_event_without_email_and_says_channel_verified_false() -> Result<()> {
    let env = env()?;
    let ext = unique("tc-unv");
    let id = env.start_task(&ext, 3600)?;
    env.complete(&ext, "done", false)?;
    let e = env.wait_event(&id)?;
    assert_eq!(e["channel_verified"], false, "positive control: the trust claim is in the token");
    assert!(e["email"].is_null(), "no email on an unverified channel: {e}");
    let names: Vec<&str> = e["claims_present"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(names.contains(&"channel_verified") && !names.contains(&"email") && !names.contains(&"username"), "{names:?}");
    Ok(())
}

/// `kubeclaw-admin user disable|enable <USER>`: prints nothing on success, so it cannot go through `AdminSession::json` (which parses stdout).
fn admin_user_cli(admin: &AdminSession, action: &str) -> Result<()> {
    let (ok, _out, stderr) = run_admin_cli(&admin.binary, &admin.addr, &["user", action, USER, "--token", &admin.token], None)?;
    ensure!(ok, "kubeclaw-admin user {action} {USER} failed: {stderr}");
    Ok(())
}

/// `registry put capability` of `body` through the real admin validation path (`Cleanup` restores echo's row afterwards).
fn admin_put(admin: &AdminSession, body: &Value) -> Result<()> {
    let path = std::env::temp_dir().join(format!("kubeclaw-e2e-tcomp-body-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?.write_all(body.to_string().as_bytes())?;
    let (ok, _out, stderr) = run_admin_cli(&admin.binary, &admin.addr, &["registry", "put", "capability", "--file", path.to_str().unwrap(), "--token", &admin.token], None)?;
    let _ = std::fs::remove_file(&path);
    ensure!(ok, "registry put failed: {stderr}");
    Ok(())
}

#[test]
fn include_result_sends_16000_characters_with_the_flag_and_the_default_does_not() -> Result<()> {
    let env = env()?;
    // default first: no result
    let (d_ext, r_ext) = (unique("tc-noresult"), unique("tc-result"));
    let d = env.start_task(&d_ext, 3600)?;
    env.complete(&d_ext, &"y".repeat(20_000), false)?;
    let e = env.wait_event(&d)?;
    assert!(e["result_chars"].is_null() && e["result_truncated"].is_null(), "{e}");
    // opt in through the real admin PUT validation path
    let mut manifest = env.admin.json(&["registry", "get", "capability", "--name", "echo"])?;
    manifest.as_object_mut().unwrap().remove("health");
    manifest["hook_config"] = json!({ (HOOK): {"include_result": true} });
    ensure!(manifest["image"].as_str().is_some_and(|i| i.contains("@sha256:")), "unexpected image {}", manifest["image"]);
    admin_put(&env.admin, &manifest)?;
    let r = env.start_task(&r_ext, 3600)?;
    env.complete(&r_ext, &"x".repeat(20_000), false)?;
    let e = env.wait_event(&r)?;
    assert_eq!(e["result_chars"], 16_000, "{e}");
    assert_eq!(e["result_truncated"], true);
    let audit = psql_scalar(&format!("SELECT reason FROM authz_audit WHERE via = 'task_event' AND resource = 'capability:echo' AND reason LIKE '%task={r} %'"))?;
    assert!(audit.ends_with("result_included=true"), "{audit}");
    assert_eq!(env.outbox(&r, "echo", "result_text")?, "", "the snapshot is gone once delivered");
    Ok(())
}

#[test]
fn the_event_arrives_while_the_user_is_offline_and_the_follow_up_stays_pending() -> Result<()> {
    let mut env = env()?;
    let ext = unique("tc-offline");
    let id = env.start_task(&ext, 3600)?;
    env.adapter = None; // the adapter session is gone: the chat follow-up cannot be delivered
    std::thread::sleep(Duration::from_secs(2));
    env.complete(&ext, "done", false)?;
    wait_for("the event to be delivered with no adapter attached", || env.describe(&id), || {
        Ok((env.outbox(&id, "echo", "delivered_at IS NOT NULL")? == "true").then_some(()))
    })?;
    assert_eq!(psql_scalar(&format!("SELECT delivery_status FROM task WHERE id = '{id}'"))?, "pending", "the follow-up is still waiting for a session: the property that motivates the hook");
    env.restart_adapter()?;
    assert!(env.event_for(&id)?.is_some(), "echo recorded it");
    Ok(())
}

#[test]
fn a_disabled_principal_is_deferred_and_told_exactly_once_after_reenable() -> Result<()> {
    let env = env()?;
    let ext = unique("tc-disabled");
    let id = env.start_task(&ext, 3600)?;
    admin_user_cli(&env.admin, "disable")?;
    env.complete(&ext, "done", false)?;
    wait_for("the row to be deferred", || env.describe(&id), || {
        Ok((env.outbox(&id, "echo", "last_error")? == "principal_not_active").then_some(()))
    })?;
    assert_eq!(env.outbox(&id, "echo", "delivered_at IS NOT NULL")?, "false", "nothing is sent for a disabled user");
    admin_user_cli(&env.admin, "enable")?;
    let e = env.wait_event(&id)?;
    assert_eq!(e["status"], "completed");
    let n = env.events()?.iter().filter(|x| x["task_id"] == id.as_str()).count();
    assert_eq!(n, 1, "told exactly once after the re-enable");
    Ok(())
}

#[test]
fn an_unready_notifier_gets_the_event_by_retry_with_the_same_event_id() -> Result<()> {
    let env = env()?;
    let ext = unique("tc-retry");
    let id = env.start_task(&ext, 3600)?;
    kubectl(&["-n", NAMESPACE, "scale", "deployment/capability-echo", "--replicas=0"])?;
    wait_for("echo's pod to be gone", || kubectl(&["-n", NAMESPACE, "get", "pods", "-l", "app=capability-echo"]).unwrap_or_default(), || {
        let out = kubectl(&["-n", NAMESPACE, "get", "pods", "-l", "app=capability-echo", "-o", "name"])?;
        Ok(out.trim().is_empty().then_some(()))
    })?;
    env.complete(&ext, "done", false)?;
    wait_for("a failed attempt to be recorded", || env.describe(&id), || {
        Ok((env.outbox(&id, "echo", "attempts")?.parse::<i32>().unwrap_or(0) >= 1 && env.outbox(&id, "echo", "delivered_at IS NOT NULL")? == "false").then_some(()))
    })?;
    let event_id = env.outbox(&id, "echo", "event_id")?;
    kubectl(&["-n", NAMESPACE, "scale", "deployment/capability-echo", "--replicas=1"])?;
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: capability-echo did not come back");
    }
    // At the overlay's short probe interval (KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS) echo may be `unreachable` by now, and its
    // tools stay hidden from turns until a probe sees it again: wait for that here, so the next test's `start_task` turn finds
    // echo's tools. Not part of what this test asserts; the retry assertions below are unchanged.
    ticks::wait_capability_reachable(&env.admin, "echo")?;
    let e = env.wait_event(&id)?;
    assert_eq!(e["event_id"].as_str(), Some(event_id.as_str()), "the retry carries the same event_id (dedupe key)");
    let audit = psql_scalar(&format!("SELECT reason FROM authz_audit WHERE via = 'task_event' AND resource = 'capability:echo' AND reason LIKE '%task={id} %'"))?;
    let attempts: i32 = audit.split("attempts=").nth(1).and_then(|r| r.split_whitespace().next()).and_then(|n| n.parse().ok()).context("attempts= in the audit row")?;
    assert!(attempts >= 2, "delivered by a retry: {audit}");
    Ok(())
}
