// e2e/tests/task_state.rs
//
// A capability reads and extends its own task, is told per call whether a task handle may start a task, and an operator sees the progress
// note and the task tree (docs/specs/2026-12-26-v2-task-state-and-visibility.md). The harness is the one of task_budgets.rs: the test
// process plays the engine worker of `capability-echo` (a chat turn calls `echo__slow_task`, which creates the capability task; the worker
// holds the CLI-minted `svc:echo` token and calls the gateway through the broker's `/kubeclaw-gateway` route).
//
//   1. `GET /v1/tasks/:external_id` answers the task's state; `POST /v1/tasks/:external_id/extend` moves its deadline later (equal is a
//      200 no-op, earlier is `400 invalid_deadline`, an unknown id is an empty 404).
//   2. A task the user cancels reads `cancelled` with `end_reason` `cancelled` and `actor` `user`, and the read carries neither
//      `cancelled_by` nor `cancel_reason`.
//   3. A model turn calling `echo__echo_meta` sees `"kubeclaw/tasks_allowed": true` in the request `_meta`.
//   4. A progress note shows in `GET /admin/tasks/:id`, and `GET /admin/tasks/:id/tree` lists the task with its child run.
//
// A test needs a reachable e2e cluster: `World::new` fails (naming the missing cluster) before it changes anything when kubectl, the
// deployments or the signing key cannot be reached, and the cleanup refuses to run unless the context is a dedicated e2e cluster.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) with the images rebuilt from this branch (the coordinator,
// the broker, capability-echo's `tasks_allowed` rendering) and `--test-threads=1` (the tests also serialize on a mutex).
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use kubeclaw_capability_sdk::{AgentRuns, GatewayError, RunView, StartRun, TaskDelegation};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "tsv-alice";
const CHANNEL: &str = "tsv-alice-http";
/// The channel-native identity the fixture links to every seeded user (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "tsv-admin";
const ADMIN_PW: &str = "tsv-admin-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const PROFILE: &str = "general";
/// Every parent external id of this suite starts with this (the cleanup keys on it).
const EXT_PREFIX: &str = "tsv-";
const BUDGET: Duration = Duration::from_secs(120);
/// The deadline `slow_task` gives its task.
const START_DEADLINE: i64 = 3600;

/// Removes this suite's tasks and conversations, pass or fail. Children first (they reference the parent), then parents, then conversations.
struct Cleanup;

impl Cleanup {
    fn sweep() {
        if let Err(e) = assert_e2e_cluster() {
            panic!("task_state cleanup refused: {e:#}");
        }
        for sql in [
            format!(
                "DELETE FROM task WHERE source = 'agent' AND parent_task_id IN (SELECT id FROM task WHERE external_id LIKE '{EXT_PREFIX}%')"
            ),
            format!("DELETE FROM task WHERE external_id LIKE '{EXT_PREFIX}%'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM quota_bucket WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("task_state cleanup failed ({sql}): {e:#}");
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

/// The seeded cluster state of one test. Field order is drop order: the adapter stops before its port-forwards, the cleanup runs last.
struct World {
    adapter: ChannelHttpProcess,
    admin: AdminSession,
    /// `svc:echo`'s service token: the capability's engine worker identity.
    svc_echo: String,
    broker_pf: PortForward,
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
        let uses = format!(
            "echo:{}",
            json!({"tasks": true, "llm": true, "agents": [{"profile": PROFILE, "tools": ["http_get"]}]})
        );
        let credential = seed_e2e_fixture_with_capability_and(
            CHANNEL,
            USER,
            &[
                "capability:echo",
                "tool:kubeclaw/run_agent",
                "tool:kubeclaw/cancel_task",
                "agent:general",
                "tool:http_get",
                "llm:messages",
            ],
            &[("echo", ECHO_ENDPOINT, &[])],
            &[
                "--capability-uses",
                &uses,
                "--register-tool",
                "http_get:tool-http-get:e2e:echo-passthrough",
                "--grant-tool",
                "http_get",
            ],
        )?;
        let credential_file = write_temp_credential("tsv-alice", &credential);
        let adapter = ChannelHttpProcess::start(
            &binary,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            CHANNEL,
            &credential_file,
        )?;
        let svc_echo = mint_service_token(&admin, "echo")?;
        Ok(World {
            adapter,
            admin,
            svc_echo,
            broker_pf: PortForward::start("broker", 8443)?,
            _credential_file: credential_file,
            _coord_pf: coord_pf,
            _cleanup: cleanup,
            _serial: serial,
        })
    }

    fn gateway_url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/kubeclaw-gateway",
            self.broker_pf.local_port
        )
    }

    /// One model turn calling `echo__slow_task`: the capability task row exists afterwards, running.
    fn start_task(&self, label: &str) -> Result<Parent> {
        let ext = unique(&format!("{EXT_PREFIX}{label}"));
        let conv = unique("tsv-conv");
        let args = json!({"external_id": ext, "deadline_seconds": START_DEADLINE, "description": "tsv task"});
        let reply = self.adapter.say(
            NATIVE_USER,
            &conv,
            &format!("CALL_TOOL:echo__slow_task:{args}"),
            &unique("tsv-key"),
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

    /// `GET /v1/tasks/<ext>` with the worker's token: (status, body text).
    fn read(&self, ext: &str) -> Result<(u16, String)> {
        gateway_get_via_broker(
            self.broker_pf.local_port,
            &format!("/v1/tasks/{ext}"),
            &self.svc_echo,
        )
    }

    /// The read as JSON; the status must be 200.
    fn read_json(&self, ext: &str) -> Result<Value> {
        let (status, body) = self.read(ext)?;
        ensure!(status == 200, "GET /v1/tasks/{ext}: {status} {body}");
        serde_json::from_str(&body).with_context(|| format!("the read was not JSON: {body}"))
    }

    /// `POST /v1/tasks/<ext>/extend` with `deadline_seconds`: (status, body text).
    fn extend(&self, ext: &str, deadline_seconds: i64) -> Result<(u16, String)> {
        gateway_post_via_broker(
            self.broker_pf.local_port,
            &format!("/v1/tasks/{ext}/extend"),
            &self.svc_echo,
            &json!({"deadline_seconds": deadline_seconds}),
        )
    }

    /// The seconds between the stored creation time and the stored deadline of a task, on the database clock.
    fn stored_deadline_seconds(&self, p: &Parent) -> Result<i64> {
        psql_scalar(&format!(
            "SELECT EXTRACT(EPOCH FROM deadline_at - created_at)::bigint FROM task WHERE id = '{}'",
            p.id
        ))?
        .trim()
        .parse()
        .context("the stored deadline length was not a number")
    }

    /// Completes the task through the gateway (202).
    fn complete(&self, p: &Parent) -> Result<()> {
        let (status, body) = gateway_post_via_broker(
            self.broker_pf.local_port,
            &format!("/v1/tasks/{}/complete", p.ext),
            &self.svc_echo,
            &json!({"content": [{"type": "text", "text": "tsv engine finished"}], "isError": false}),
        )?;
        ensure!(status == 202, "completing {}: {status} {body}", p.ext);
        Ok(())
    }
}

fn wait_for<T>(
    what: &str,
    describe: impl Fn() -> String,
    probe: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    wait_until(what, BUDGET, Duration::from_millis(500), probe, describe)
}

/// Parses an RFC 3339 member of a JSON object.
fn instant(v: &Value, member: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    let text = v[member]
        .as_str()
        .with_context(|| format!("no `{member}` text in {v}"))?;
    Ok(chrono::DateTime::parse_from_rfc3339(text)
        .with_context(|| format!("`{member}` is not RFC 3339: {text}"))?
        .with_timezone(&chrono::Utc))
}

// ---------- the SDK side (async), driven from blocking test code ----------

/// A task delegation and the run client of ONE parent task, as the capability's engine would hold them.
struct Engine {
    runs: AgentRuns,
    delegation: TaskDelegation,
}

impl Engine {
    fn new(gateway_url: &str, svc_token: &str, ext: &str) -> Engine {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(30))
            .build()
            .expect("an async reqwest client");
        Engine {
            runs: AgentRuns::new(http.clone(), gateway_url),
            delegation: TaskDelegation::new(http, gateway_url, svc_token, ext),
        }
    }

    /// Starts a background run; retries a busy gateway (503) or an in-flight duplicate (409) with the same key.
    async fn start(&self, task: &str, key: &str) -> Result<RunView, GatewayError> {
        let req = StartRun {
            profile: PROFILE.to_string(),
            task: task.to_string(),
            idempotency_key: Some(key.to_string()),
            ..StartRun::default()
        };
        let mut attempts = 0;
        loop {
            match self.runs.start(&self.delegation, &req).await {
                Err(GatewayError::Refused {
                    status, ref code, ..
                }) if (status == 503 || code == "request_in_progress") && attempts < 5 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Ok(started) => return Ok(started.run),
                Err(e) => return Err(e),
            }
        }
    }
}

/// A current-thread runtime for the SDK calls of one test.
fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building the tokio runtime")
}

// ---------- tests ----------

/// The capability reads `running` with a deadline, extends it, and the read and the admin view show `created_at + n`; an earlier value is
/// `400 invalid_deadline`, an equal one a 200 no-op, an unknown id an empty 404.
#[test]
fn a_capability_reads_and_extends_its_own_task() -> Result<()> {
    let w = World::new()?;
    let p = w.start_task("extend")?;

    let view = w.read_json(&p.ext)?;
    ensure!(
        view["external_id"] == p.ext && view["status"] == "running",
        "the read of a running task: {view}"
    );
    ensure!(
        view["ended_at"].is_null() && view["end_reason"].is_null() && view["actor"].is_null(),
        "a running task has no end members: {view}"
    );
    let first = instant(&view, "deadline_at")?;

    let longer = START_DEADLINE * 2;
    let (status, body) = w.extend(&p.ext, longer)?;
    ensure!(status == 200, "extend to {longer}: {status} {body}");
    let answered: Value = serde_json::from_str(&body).context("the extend answer was not JSON")?;
    let extended = instant(&answered, "deadline_at")?;
    ensure!(
        extended > first,
        "the deadline moved later: {first} then {extended}"
    );
    ensure!(
        w.stored_deadline_seconds(&p)? == longer,
        "the stored deadline is created_at + {longer} seconds"
    );

    let after = w.read_json(&p.ext)?;
    ensure!(
        instant(&after, "deadline_at")? == extended,
        "the read shows the extended deadline: {after}"
    );
    let admin = w.admin.json(&["task", "get", &p.id])?;
    // The admin API writes instants at millisecond precision; the gateway keeps the stored precision.
    ensure!(
        instant(&admin, "deadline_at")?.timestamp_millis() == extended.timestamp_millis(),
        "the admin view shows the extended deadline: {admin}"
    );

    // Equal is a 200 no-op.
    let (status, body) = w.extend(&p.ext, longer)?;
    ensure!(status == 200, "extend to the same value: {status} {body}");
    ensure!(
        w.stored_deadline_seconds(&p)? == longer,
        "an equal extension changes nothing"
    );

    // Earlier is refused and nothing moves.
    let (status, body) = w.extend(&p.ext, START_DEADLINE)?;
    ensure!(
        status == 400 && body.contains("invalid_deadline"),
        "an earlier deadline: {status} {body}"
    );
    ensure!(
        w.stored_deadline_seconds(&p)? == longer,
        "a refused extension changes nothing"
    );

    // An unknown id answers an empty 404 on both routes.
    let unknown = unique(&format!("{EXT_PREFIX}nobody"));
    let (status, body) = w.read(&unknown)?;
    ensure!(
        status == 404 && body.is_empty(),
        "the read of an unknown id: {status} {body}"
    );
    let (status, body) = w.extend(&unknown, longer)?;
    ensure!(
        status == 404 && body.is_empty(),
        "the extension of an unknown id: {status} {body}"
    );
    w.complete(&p)?;
    Ok(())
}

/// The user cancels through `kubeclaw/cancel_task` in the starting conversation: the read gives `cancelled`, `end_reason` `cancelled`,
/// `actor` `user`, and never `cancelled_by` or `cancel_reason`.
#[test]
fn a_cancelled_task_reads_its_end_reason_and_actor() -> Result<()> {
    let w = World::new()?;
    let p = w.start_task("cancel")?;
    let reply = w.adapter.say(
        NATIVE_USER,
        &p.conv,
        &format!(
            "CALL_TOOL:kubeclaw/cancel_task:{{\"task_id\":\"{}\"}}",
            p.id
        ),
        &unique("tsv-key"),
    )?;
    ensure!(
        reply.contains("cancelled"),
        "the cancel_task reply: {reply}"
    );
    let view = w.read_json(&p.ext)?;
    ensure!(
        view["status"] == "cancelled"
            && view["end_reason"] == "cancelled"
            && view["actor"] == "user",
        "the read of a cancelled task: {view}"
    );
    ensure!(
        !view["ended_at"].is_null(),
        "a cancelled task has an end time: {view}"
    );
    let members = view.as_object().context("the read is an object")?;
    ensure!(
        !members.contains_key("cancelled_by") && !members.contains_key("cancel_reason"),
        "the read discloses neither the canceller nor the stored reason: {view}"
    );
    Ok(())
}

/// A model turn calling `echo__echo_meta` returns the request `_meta`, which carries `kubeclaw/tasks_allowed` true for a capability that
/// declares `uses.tasks`.
#[test]
fn the_echo_capability_sees_tasks_allowed() -> Result<()> {
    let w = World::new()?;
    let reply = w.adapter.say(
        NATIVE_USER,
        &unique("tsv-conv"),
        "CALL_TOOL:echo__echo_meta:{}",
        &unique("tsv-key"),
    )?;
    ensure!(
        reply.contains("kubeclaw/tasks_allowed"),
        "the request _meta of a model turn names the member (is capability-echo rebuilt?): {reply}"
    );
    let (start, end) = (reply.find('{'), reply.rfind('}'));
    let (Some(s), Some(e)) = (start, end) else {
        bail!("the echo_meta reply carries no JSON object: {reply}");
    };
    let meta: Value = serde_json::from_str(&reply[s..=e])
        .with_context(|| format!("echo_meta object in {reply}"))?;
    ensure!(
        meta["kubeclaw/tasks_allowed"] == json!(true),
        "tasks_allowed is true in a model turn: {meta}"
    );
    Ok(())
}

/// The worker posts a progress note and starts one background run under the task: `GET /admin/tasks/:id` shows the note, and
/// `GET /admin/tasks/:id/tree` over plain HTTP shows the task and its one child with a `run_id`.
#[test]
fn an_operator_sees_progress_and_the_tree() -> Result<()> {
    let w = World::new()?;
    let p = w.start_task("tree")?;
    let note = "tsv halfway there";
    let (status, body) = gateway_post_via_broker(
        w.broker_pf.local_port,
        &format!("/v1/tasks/{}/progress", p.ext),
        &w.svc_echo,
        &json!({"note": note}),
    )?;
    ensure!(
        (200..300).contains(&status),
        "posting the progress note: {status} {body}"
    );
    let view = w.admin.json(&["task", "get", &p.id])?;
    ensure!(
        view["progress"] == note && !view["progress_at"].is_null(),
        "the admin view shows the progress note: {view}"
    );

    let engine = Engine::new(&w.gateway_url(), &w.svc_echo, &p.ext);
    let rt = runtime()?;
    let run = rt
        .block_on(engine.start("tsv child run", &format!("{}:child", p.ext)))
        .map_err(|e| anyhow::anyhow!("starting the child run: {e}"))?;

    let tree = wait_for(
        "the tree to list the child run",
        || format!("{:?}", tree_of(&w, &p)),
        || {
            let t = tree_of(&w, &p)?;
            Ok((t["children"].as_array().map(Vec::len) == Some(1)).then_some(t))
        },
    )?;
    ensure!(
        tree["task"]["id"] == p.id && tree["task"]["progress"] == note,
        "the tree's task: {tree}"
    );
    ensure!(
        tree["truncated"] == json!(false),
        "one child is not truncated: {tree}"
    );
    ensure!(
        tree["children"][0]["run_id"] == run.id && tree["children"][0]["kind"] == "agent_run",
        "the tree's child carries the started run: {tree}"
    );
    w.complete(&p)?;
    Ok(())
}

/// `GET /admin/tasks/<id>/tree` with the admin session's token over plain HTTP.
fn tree_of(w: &World, p: &Parent) -> Result<Value> {
    let resp = reqwest::blocking::Client::new()
        .get(format!("{}/admin/tasks/{}/tree", w.admin.addr, p.id))
        .bearer_auth(&w.admin.token)
        .timeout(Duration::from_secs(30))
        .send()
        .context("GET /admin/tasks/:id/tree")?;
    let status = resp.status().as_u16();
    let body = resp.text().context("reading the tree body")?;
    ensure!(status == 200, "the tree: {status} {body}");
    serde_json::from_str(&body).with_context(|| format!("the tree was not JSON: {body}"))
}
