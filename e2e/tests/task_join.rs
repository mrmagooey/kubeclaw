// e2e/tests/task_join.rs
//
// Task join (docs/specs/2026-10-30-v2-task-join.md section 7): tool-slow (a stand-in for an independent tool) registered as a
// BACKGROUND tool, driven through real turns (fake-llm `CALL_TOOL`): two or three Jobs of different delays are started in separate
// turns of one conversation and joined with `kubeclaw/join_tasks` in a third; the coordinator delivers ONE follow-up for the group.
//
// `slow` is flipped to reporting by SQL for the output test (the seed CLI has no reporting flag), exactly as task_progress_output.rs
// does, with the same drop guard created BEFORE the mutation.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with the coordinator, broker and tool-slow images rebuilt from this branch
// (`bash e2e/build-images.sh --load kubeclaw-e2e`), and must run with `--test-threads=1`.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "tj-user";
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "tj-http";
const ADMIN: &str = "tj-admin";
const ADMIN_PW: &str = "tj-admin-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const SLOW_IMAGE: &str = "tool-slow:e2e";
const BUDGET: Duration = Duration::from_secs(240);
const MIB: usize = 1024 * 1024;

/// Puts `slow.background_reporting` back to false on drop (created BEFORE the mutation, dropped before `Cleanup`).
struct RestoreReporting;
impl Drop for RestoreReporting {
    fn drop(&mut self) {
        if let Err(e) = psql_scalar("UPDATE tool_manifest SET background_reporting = false WHERE name = 'slow'") {
            eprintln!("could not restore the slow tool's reporting flag: {e:#}");
        }
    }
}

struct Cleanup;

impl Cleanup {
    // Deletes ALL `source = 'job'` task rows and all `capability = 'slow'` rows of the cluster: acceptable ONLY on the dedicated e2e cluster.
    fn sweep() {
        let _ = psql_scalar("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:e2e-cleanup', cancel_reason = 'e2e' WHERE source = 'job' AND status = 'running'");
        let reaped = wait_until("background Jobs to be reaped", Duration::from_secs(60), Duration::from_secs(1),
            || Ok(bg_jobs()?.is_empty().then_some(())), || format!("{:?}", bg_jobs()));
        if let Err(e) = reaped {
            eprintln!("task_join cleanup: the reaper left Jobs behind, deleting them by label: {e:#}");
        }
        if let Err(e) = kubectl(&["-n", NAMESPACE, "delete", "jobs", "-l", "kubeclaw.io/source=background", "--wait=false"]) {
            eprintln!("task_join cleanup: deleting Jobs by label failed: {e:#}");
        }
        for sql in [
            "DELETE FROM task WHERE source = 'job'".to_string(),
            "DELETE FROM task WHERE capability = 'slow' AND source = 'capability'".to_string(),
            format!("DELETE FROM task_group WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM quota_bucket WHERE kind = 'llm_call' AND principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("task_join cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

fn bg_jobs() -> Result<Vec<String>> {
    Ok(job_names()?.into_iter().filter(|n| n.starts_with("kubeclaw-bg-")).collect())
}

fn wait_for<T>(what: &str, describe: impl Fn() -> String, probe: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    wait_until(what, BUDGET, Duration::from_millis(500), probe, describe)
}

struct Env {
    adapter: ChannelHttpProcess,
    admin: AdminSession,
    _restore: RestoreReporting,
    _cleanup: Cleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
    // kept alive for the adapter's lifetime
    _coord_pf: PortForward,
    _credential_file: std::path::PathBuf,
}

fn env(reporting: bool) -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    background_jobs_configured(&admin)?;
    Cleanup::sweep();
    let credential = seed_e2e_fixture_with_capability_and(
        CHANNEL,
        USER,
        &["tool:slow", "tool:kubeclaw/list_tasks", "tool:kubeclaw/cancel_task", "tool:kubeclaw/join_tasks", "capability:slow"],
        &[("slow", ECHO_ENDPOINT, &[])],
        &[
            "--register-tool", &format!("slow:{SLOW_IMAGE}:"),
            "--tool-background", "slow:600",
            "--capability-uses", r#"slow:{"tasks":true}"#,
        ],
    )?;
    let restore = RestoreReporting;
    if reporting {
        psql_scalar("UPDATE tool_manifest SET background_reporting = true WHERE name = 'slow'")?;
    }
    let credential_file = write_temp_credential("tj", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(&binary, &format!("http://127.0.0.1:{}", coord_pf.local_port), CHANNEL, &credential_file)?;
    Ok(Env {
        adapter,
        admin,
        _restore: restore,
        _cleanup: Cleanup,
        _serial: serial,
        _coord_pf: coord_pf,
        _credential_file: credential_file,
    })
}

impl Env {
    /// One model turn calling `slow` with `args`; returns the final text (which carries the started handle).
    fn start(&self, conv: &str, args: Value) -> Result<String> {
        self.adapter.say(NATIVE_USER, conv, &format!("CALL_TOOL:slow:{args}"), &unique("tj-key"))
    }

    /// The id from `task <id> started: background tool slow`.
    fn handle(reply: &str) -> Result<String> {
        let rest = reply.split("task ").nth(1).ok_or_else(|| anyhow!("no task handle in: {reply}"))?;
        let id = rest.split_whitespace().next().unwrap_or_default().to_string();
        ensure!(reply.contains(&format!("task {id} started: background tool slow")), "unexpected handle text: {reply}");
        ensure!(reply.contains("; to receive several tasks' results in one reply, call kubeclaw/join_tasks with their ids"), "the join sentence is missing: {reply}");
        Ok(id)
    }

    /// Starts a Job in `conv` and returns its id.
    fn start_job(&self, conv: &str, args: Value) -> Result<String> {
        Env::handle(&self.start(conv, args)?)
    }

    /// One model turn calling `kubeclaw/join_tasks`; returns the reply text.
    fn join(&self, conv: &str, ids: &[&str], wait_seconds: Option<u64>) -> Result<String> {
        let mut args = json!({ "task_ids": ids });
        if let Some(w) = wait_seconds {
            args["wait_seconds"] = json!(w);
        }
        self.adapter.say(NATIVE_USER, conv, &format!("CALL_TOOL:kubeclaw/join_tasks:{args}"), &unique("tj-key"))
    }

    fn column(&self, id: &str, col: &str) -> Result<String> {
        psql_scalar(&format!("SELECT {col} FROM task WHERE id = '{id}'"))
    }

    fn unsolicited(&self) -> Result<Vec<Value>> {
        let resp = reqwest::blocking::Client::new().get(format!("http://{}/unsolicited", self.adapter.http_addr)).timeout(Duration::from_secs(10)).send().context("GET /unsolicited")?;
        let v: Value = resp.json().context("/unsolicited was not JSON")?;
        v["ends"].as_array().cloned().ok_or_else(|| anyhow!("no ends array: {v}"))
    }

    fn describe(&self, id: &str) -> String {
        let row = psql_scalar(&format!("SELECT status || ' / ' || delivery_status || ' / group=' || COALESCE(group_id::text, '-') FROM task WHERE id = '{id}'"))
            .unwrap_or_else(|e| format!("(unreadable: {e:#})"));
        let job = kubectl(&["-n", NAMESPACE, "get", "job", &format!("kubeclaw-bg-{id}"), "-o", "jsonpath={.status}"]).unwrap_or_else(|e| format!("(no Job: {e:#})"));
        format!("row: {row}; job status: {job}")
    }

    /// Every unsolicited End after `skip` (a follow-up is an End with no model turn of the test's own).
    /// Waits until at least `n` follow-up Ends (text carries the task header) reached the adapter after `skip`: the DB says
    /// `delivered` at persist time, before the model call and before the End arrives.
    fn wait_ends(&self, skip: usize, n: usize) -> Result<Vec<Value>> {
        wait_for("the follow-up End(s) at the adapter", || format!("{} ends so far", self.followups(skip).map(|v| v.len()).unwrap_or(0)), || {
            let v = self.followups(skip)?;
            Ok((v.len() >= n).then_some(v))
        })
    }

    fn followups(&self, skip: usize) -> Result<Vec<Value>> {
        Ok(self.new_ends(skip)?.into_iter().filter(|e| e["text"].as_str().is_some_and(|t| t.contains("[background task "))).collect())
    }

    /// After an idle period (two scheduler ticks) no further follow-up appeared.
    fn assert_ends_stay(&self, skip: usize, n: usize) -> Result<()> {
        std::thread::sleep(Duration::from_secs(12));
        let again = self.followups(skip)?;
        ensure!(again.len() == n, "expected {n} follow-up(s) after the idle period: {again:?}");
        Ok(())
    }

    fn new_ends(&self, skip: usize) -> Result<Vec<Value>> {
        Ok(self.unsolicited()?.into_iter().skip(skip).collect())
    }

    /// The stored tool-result texts (`message.role = 'tool'`) of the conversation, oldest first.
    fn tool_rows(&self, conv_ref: &str) -> Result<Vec<String>> {
        let out = psql_scalar(&format!(
            "SELECT COALESCE(string_agg(m.content->0->>'content', E'\\x1f' ORDER BY m.id), '') FROM message m \
             JOIN conversation c ON c.id = m.conversation_id \
             WHERE c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv_ref}' AND m.role = 'tool' AND m.content->0->>'tool_use_id' LIKE 'toolu_task_%'"
        ))?;
        Ok(out.split('\u{1f}').filter(|s| !s.is_empty()).map(str::to_string).collect())
    }
}

#[test]
fn model_starts_two_background_jobs_and_joins_them() -> Result<()> {
    let env = env(false)?;
    let conv = unique("tj-conv");
    let before = env.unsolicited()?.len();
    let a = env.start_job(&conv, json!({"seconds": 20, "echo": "alpha-result"}))?;
    let b = env.start_job(&conv, json!({"seconds": 32, "echo": "beta-result"}))?;
    let reply = env.join(&conv, &[&a, &b], None)?;
    assert!(reply.contains(&format!("tasks {a}, {b} joined as ")), "{reply}");
    assert!(reply.contains("after 3600 seconds;"), "{reply}");
    let group = env.column(&a, "group_id")?;
    assert_eq!(env.column(&b, "group_id")?, group, "both rows carry the same group");
    // the operator view shows the group
    let shown = env.admin.json(&["task", "get", &a])?;
    assert_eq!(shown["group"], group.as_str(), "{shown}");
    // exactly ONE follow-up for the group, when the slower Job is done (both results in the stored rows)
    wait_for("the group follow-up", || format!("{} | {}", env.describe(&a), env.describe(&b)), || {
        Ok((psql_scalar(&format!("SELECT status FROM task_group WHERE id = '{group}'"))? == "delivered").then_some(()))
    })?;
    let ends = env.wait_ends(before, 1)?;
    assert_eq!(ends.len(), 1, "ONE follow-up, not one per task: {ends:?}");
    let rows = env.tool_rows(&conv)?;
    assert_eq!(rows.len(), 2, "one tool row per member: {rows:?}");
    assert!(rows[0].starts_with(&format!("results of task group {group} (2 of 2 tasks)\n")), "{}", rows[0]);
    assert!(rows[0].contains("alpha-result") && rows[1].contains("beta-result"), "creation order, each its own result: {rows:?}");
    assert!(!rows[1].contains("task group"), "the header rides the first result only");
    for id in [&a, &b] {
        assert_eq!(env.column(id, "delivery_status")?, "delivered");
        assert_eq!(env.column(id, "group_id")?, group);
    }
    // a second tick adds nothing
    env.assert_ends_stay(before, 1)?;
    Ok(())
}

#[test]
fn join_wait_expiry_splits_delivery() -> Result<()> {
    let env = env(false)?;
    let conv = unique("tj-conv");
    let before = env.unsolicited()?.len();
    let fast = env.start_job(&conv, json!({"seconds": 20, "echo": "fast-result"}))?;
    let slow = env.start_job(&conv, json!({"seconds": 44, "echo": "slow-result"}))?;
    env.join(&conv, &[&fast, &slow], Some(60))?;
    let group = env.column(&fast, "group_id")?;
    wait_for("the fast Job to finish", || env.describe(&fast), || Ok((env.column(&fast, "status")? == "completed").then_some(())))?;
    // advance the wait in the database (the 60 s minimum is real time; the test must not sleep it)
    psql_scalar(&format!("UPDATE task_group SET wait_until = now() - interval '1 second' WHERE id = '{group}'"))?;
    wait_for("the first follow-up (the finished member, alone in the group)", || env.describe(&fast), || Ok((env.column(&fast, "delivery_status")? == "delivered").then_some(())))?;
    assert_eq!(env.column(&slow, "group_id")?, "", "the running member left the group");
    let rows = env.tool_rows(&conv)?;
    assert!(rows.len() == 1 && rows[0].starts_with(&format!("results of task group {group} (1 of 2 tasks)")) && rows[0].contains("fast-result"), "{rows:?}");
    // later: the other one delivers alone in its own follow-up
    wait_for("the second follow-up", || env.describe(&slow), || Ok((env.column(&slow, "delivery_status")? == "delivered").then_some(())))?;
    let ends = env.wait_ends(before, 2)?;
    assert_eq!(ends.len(), 2, "two follow-ups after an expired wait: {ends:?}");
    let rows = env.tool_rows(&conv)?;
    assert!(rows.len() == 2 && rows[1].contains("slow-result") && !rows[1].contains("task group"), "{rows:?}");
    Ok(())
}

#[test]
fn cancelled_member_is_left_out() -> Result<()> {
    let env = env(false)?;
    let conv = unique("tj-conv");
    let before = env.unsolicited()?.len();
    let keep = env.start_job(&conv, json!({"seconds": 20, "echo": "kept-result"}))?;
    let drop_me = env.start_job(&conv, json!({"seconds": 300}))?;
    env.join(&conv, &[&keep, &drop_me], None)?;
    let group = env.column(&keep, "group_id")?;
    let cancel = env.adapter.say(NATIVE_USER, &conv, &format!("CALL_TOOL:kubeclaw/cancel_task:{{\"task_id\":\"{drop_me}\"}}"), &unique("tj-key"))?;
    assert!(cancel.contains("cancelled"), "{cancel}");
    wait_for("the group follow-up", || env.describe(&keep), || {
        Ok((psql_scalar(&format!("SELECT status FROM task_group WHERE id = '{group}'"))? == "delivered").then_some(()))
    })?;
    let rows = env.tool_rows(&conv)?;
    assert_eq!(rows.len(), 1, "one result: {rows:?}");
    assert!(
        rows[0].starts_with(&format!("results of task group {group} (1 of 2 tasks); cancelled: {drop_me}\n")),
        "the cancelled id is in the header: {}",
        rows[0]
    );
    assert!(rows[0].contains("kept-result"));
    assert_eq!(env.column(&drop_me, "delivery_status")?, "none", "a cancelled task never delivers");
    let ends = env.wait_ends(before, 1)?;
    assert_eq!(ends.len(), 1, "{ends:?}");
    env.assert_ends_stay(before, 1)?;
    Ok(())
}

#[test]
fn joined_reporting_jobs_deliver_outputs_in_one_followup() -> Result<()> {
    let env = env(true)?;
    let conv = unique("tj-conv");
    let before = env.unsolicited()?.len();
    let a = env.start_job(&conv, json!({"seconds": 20, "report": {"output_bytes": MIB}}))?;
    let b = env.start_job(&conv, json!({"seconds": 32, "report": {"output_bytes": 2 * MIB}}))?;
    env.join(&conv, &[&a, &b], None)?;
    let group = env.column(&a, "group_id")?;
    wait_for("the group follow-up", || format!("{} | {}", env.describe(&a), env.describe(&b)), || {
        Ok((psql_scalar(&format!("SELECT status FROM task_group WHERE id = '{group}'"))? == "delivered").then_some(()))
    })?;
    let ends = env.wait_ends(before, 1)?;
    assert_eq!(ends.len(), 1, "{ends:?}");
    env.assert_ends_stay(before, 1)?;
    // both blobs are attached to the ONE End and bound to the ONE assistant message; both outputs' handles are in the stored rows
    let atts = ends[0]["attachments"].as_array().ok_or_else(|| anyhow!("no attachments in {}", ends[0]))?;
    assert_eq!(atts.len(), 2, "{}", ends[0]);
    let shas: Vec<String> = atts.iter().map(|a| a["sha256"].as_str().unwrap_or_default().to_string()).collect();
    assert_ne!(shas[0], shas[1]);
    let rows = env.tool_rows(&conv)?;
    for (row, sha) in rows.iter().zip(&shas) {
        assert!(row.contains(&format!("output attached as att_{} (", &sha[..12])), "{row}");
    }
    let bound = psql_scalar(&format!("SELECT count(DISTINCT message_id) || '/' || count(*) FROM message_attachment WHERE sha256 IN ('{}', '{}')", shas[0], shas[1]))?;
    assert_eq!(bound, "1/2", "two blobs on one assistant message");
    for id in [&a, &b] {
        assert_eq!(env.column(id, "COALESCE(output_sha256, 'cleared') || '/' || output_staged")?, "cleared/0");
    }
    Ok(())
}

#[test]
fn operator_list_shows_group() -> Result<()> {
    let env = env(false)?;
    let conv = unique("tj-conv");
    let a = env.start_job(&conv, json!({"seconds": 200}))?;
    let b = env.start_job(&conv, json!({"seconds": 200}))?;
    let lone = env.start_job(&conv, json!({"seconds": 200}))?;
    env.join(&conv, &[&a, &b], None)?;
    let group = env.column(&a, "group_id")?;
    let listed = env.admin.json(&["task", "list", "--limit", "50"])?;
    // `kubeclaw-admin task list` prints a bare JSON array (as e2e/tests/background_tasks.rs does: `listed.as_array()`)
    let items = listed.as_array().ok_or_else(|| anyhow!("task list is not an array: {listed}"))?;
    let group_of = |id: &str| items.iter().find(|t| t["id"] == id).map(|t| t["group"].clone());
    assert_eq!(group_of(&a), Some(json!(group)), "{listed}");
    assert_eq!(group_of(&b), Some(json!(group)));
    assert_eq!(group_of(&lone), Some(Value::Null), "positive control: an ungrouped task lists null");
    // the model's own list shows it too
    let model_list = env.adapter.say(NATIVE_USER, &conv, "CALL_TOOL:kubeclaw/list_tasks:{}", &unique("tj-key"))?;
    let compact = model_list.replace(' ', "");
    assert!(compact.contains(&format!("\"group\":\"{group}\"")), "{model_list}");
    for id in [&a, &b, &lone] {
        env.admin.json(&["task", "cancel", id])?;
    }
    Ok(())
}

#[test]
fn ungrouped_jobs_still_deliver_separately() -> Result<()> {
    let env = env(false)?;
    let before = env.unsolicited()?.len();
    let a = env.start_job(&unique("tj-conv"), json!({"seconds": 3, "echo": "one"}))?;
    let b = env.start_job(&unique("tj-conv"), json!({"seconds": 3, "echo": "two"}))?;
    wait_for("both follow-ups", || format!("{} | {}", env.describe(&a), env.describe(&b)), || {
        Ok((env.column(&a, "delivery_status")? == "delivered" && env.column(&b, "delivery_status")? == "delivered").then_some(()))
    })?;
    let ends = env.wait_ends(before, 2)?;
    assert_eq!(ends.len(), 2, "no join: one follow-up per task: {ends:?}");
    assert_eq!(psql_scalar("SELECT count(*) FROM task_group")?, "0");
    Ok(())
}
