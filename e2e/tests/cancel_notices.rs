// e2e/tests/cancel_notices.rs
//
// Durable capability cancel notices (docs/specs/2026-12-26-v2-guard-coverage.md GC17): when a capability task is cancelled, the
// coordinator tells the capability with a `notifications/cancelled` whose `_meta["kubeclaw/task"]` names the task, its `status`, an
// `end_reason` and an `actor`. `capability-echo` records every such notification (with the `task` object) and returns the list through
// its `cancel_events` tool, which a model turn calls here.
//
//   1. The user cancels the task through `kubeclaw/cancel_task` in the conversation that started it: `end_reason = cancelled`,
//      `actor = user`.
//   2. An operator cancels another task through the admin API (`kubeclaw-admin task cancel`): `end_reason = cancelled`,
//      `actor = operator`.
//
// Each test asserts that exactly one entry for its task arrives (a short settle period after the first one; delivery is at least once in
// general, but a healthy capability sees one notice).
//
// A test needs a reachable e2e cluster: `World::new` fails (naming the missing cluster) before it changes anything when kubectl, the
// deployments or the signing key cannot be reached, and the cleanup refuses to run unless the context is a dedicated e2e cluster.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) with the images rebuilt from this branch (migration 0129,
// the coordinator, capability-echo's recorded `task` member) and `--test-threads=1` (the tests also serialize on a mutex).
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "cnl-alice";
const CHANNEL: &str = "cnl-alice-http";
/// The channel-native identity the fixture links to every seeded user (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "cnl-admin";
const ADMIN_PW: &str = "cnl-admin-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
/// Every parent external id of this suite starts with this (the cleanup keys on it).
const EXT_PREFIX: &str = "cnl-";
/// One wait for a state change; the sweep that sends the notice runs on an interval, so this is generous.
const BUDGET: Duration = Duration::from_secs(180);
/// How long a second entry for the same task is waited for after the first one arrived.
const SETTLE: Duration = Duration::from_secs(15);

/// Removes this suite's tasks and conversations, pass or fail.
struct Cleanup;

impl Cleanup {
    fn sweep() {
        if let Err(e) = assert_e2e_cluster() {
            panic!("cancel_notices cleanup refused: {e:#}");
        }
        for sql in [
            format!("DELETE FROM task WHERE external_id LIKE '{EXT_PREFIX}%'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM quota_bucket WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("cancel_notices cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

/// A capability task started through a chat turn, and the conversation that started it.
struct Parent {
    ext: String,
    id: String,
    conv: String,
}

/// The seeded cluster state of one test. Field order is drop order: the adapter stops before its port-forward, the cleanup runs last.
struct World {
    adapter: ChannelHttpProcess,
    admin: AdminSession,
    _credential_file: std::path::PathBuf,
    _coord_pf: PortForward,
    _cleanup: Cleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl World {
    fn new() -> Result<World> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready
        {
            bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
        }
        Cleanup::sweep();
        let cleanup = Cleanup;
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        background_tasks_configured(&admin)?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let binary = channel_http_binary()?;
        let credential = seed_e2e_fixture_with_capability_and(
            CHANNEL,
            USER,
            &["capability:echo", "tool:kubeclaw/cancel_task"],
            &[("echo", ECHO_ENDPOINT, &[])],
            &["--capability-uses", "echo:{\"tasks\": true}"],
        )?;
        let credential_file = write_temp_credential("cnl-alice", &credential);
        let adapter = ChannelHttpProcess::start(
            &binary,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            CHANNEL,
            &credential_file,
        )?;
        Ok(World {
            adapter,
            admin,
            _credential_file: credential_file,
            _coord_pf: coord_pf,
            _cleanup: cleanup,
            _serial: serial,
        })
    }

    /// One model turn calling `echo__slow_task`: the capability task row exists afterwards, running.
    fn start_task(&self, label: &str) -> Result<Parent> {
        let ext = unique(&format!("{EXT_PREFIX}{label}"));
        let conv = unique("cnl-conv");
        let args = json!({"external_id": ext, "deadline_seconds": 3600, "description": "cnl task"});
        let reply = self.adapter.say(
            NATIVE_USER,
            &conv,
            &format!("CALL_TOOL:echo__slow_task:{args}"),
            &unique("cnl-key"),
        )?;
        ensure!(
            reply.contains("started:"),
            "PRECONDITION: capability-echo has no slow_task tool or the coordinator did not register the task (reply: {reply}); \
             rebuild the images and re-apply with `cd e2e && ./cluster-up.sh`"
        );
        let id = psql_scalar(&format!(
            "SELECT id FROM task WHERE capability = 'echo' AND external_id = '{ext}'"
        ))?;
        ensure!(!id.is_empty(), "no task row for external_id {ext}");
        let row = psql_scalar(&format!(
            "SELECT source || '|' || status FROM task WHERE id = '{id}'"
        ))?;
        ensure!(row == "capability|running", "the task row: {row}");
        Ok(Parent { ext, id, conv })
    }

    /// The entries echo recorded for `notifications/cancelled`, read through a model turn calling `cancel_events`.
    fn cancel_events(&self) -> Result<Vec<Value>> {
        let reply = self.adapter.say(
            NATIVE_USER,
            &unique("cnl-conv"),
            "CALL_TOOL:echo__cancel_events:{}",
            &unique("cnl-key"),
        )?;
        let (start, end) = (reply.find('['), reply.rfind(']'));
        let (Some(s), Some(e)) = (start, end) else {
            bail!("the cancel_events reply carries no JSON list (is capability-echo rebuilt?): {reply}");
        };
        let list: Value = serde_json::from_str(&reply[s..=e])
            .with_context(|| format!("cancel_events list in {reply}"))?;
        Ok(list.as_array().cloned().unwrap_or_default())
    }

    /// The recorded notices whose `task.external_id` is `ext`.
    fn notices_for(&self, ext: &str) -> Result<Vec<Value>> {
        Ok(self
            .cancel_events()?
            .into_iter()
            .filter(|e| e["task"]["external_id"] == ext)
            .collect())
    }

    /// Waits for the first notice of `ext`, lets the settle period pass and returns the notices then recorded.
    fn notices_after_settle(&self, ext: &str) -> Result<Vec<Value>> {
        wait_until(
            "the capability to receive the task-ended notice",
            BUDGET,
            Duration::from_secs(3),
            || Ok((!self.notices_for(ext)?.is_empty()).then_some(())),
            || format!("{:?}", self.notices_for(ext)),
        )?;
        std::thread::sleep(SETTLE);
        self.notices_for(ext)
    }
}

/// The task is cancelled in the database before the notice assertions: a notice for a task that is not cancelled would be a different bug.
fn assert_cancelled(p: &Parent) -> Result<()> {
    let status = psql_scalar(&format!("SELECT status FROM task WHERE id = '{}'", p.id))?;
    ensure!(status == "cancelled", "task {} status: {status}", p.ext);
    Ok(())
}

fn assert_one_notice(notices: &[Value], ext: &str, actor: &str) {
    assert_eq!(
        notices.len(),
        1,
        "exactly one notice for {ext}: {notices:?}"
    );
    let task = &notices[0]["task"];
    assert_eq!(task["status"], "cancelled", "{task}");
    assert_eq!(task["end_reason"], "cancelled", "{task}");
    assert_eq!(task["actor"], actor, "{task}");
    assert_eq!(notices[0]["reason"], "task cancelled", "{:?}", notices[0]);
}

#[test]
fn a_cancelled_task_notice_reaches_the_capability_with_end_reason_and_actor() -> Result<()> {
    let w = World::new()?;
    let p = w.start_task("user")?;
    // The user cancels from the conversation that started the task.
    let reply = w.adapter.say(
        NATIVE_USER,
        &p.conv,
        &format!(
            "CALL_TOOL:kubeclaw/cancel_task:{{\"task_id\":\"{}\"}}",
            p.id
        ),
        &unique("cnl-key"),
    )?;
    ensure!(
        reply.contains("cancelled"),
        "the cancel_task reply: {reply}"
    );
    assert_cancelled(&p)?;
    let notices = w.notices_after_settle(&p.ext)?;
    assert_one_notice(&notices, &p.ext, "user");
    Ok(())
}

#[test]
fn an_operator_cancel_notice_names_the_operator_as_actor() -> Result<()> {
    let w = World::new()?;
    let p = w.start_task("operator")?;
    w.admin.json(&["task", "cancel", &p.id])?;
    assert_cancelled(&p)?;
    let notices = w.notices_after_settle(&p.ext)?;
    assert_one_notice(&notices, &p.ext, "operator");
    Ok(())
}
