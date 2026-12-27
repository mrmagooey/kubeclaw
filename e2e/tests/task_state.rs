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
//   5. `GET /v1/tasks` lists the capability's own tasks, newest first, by effective status and in pages; another capability's task is
//      never listed; a listed id can be read and extended; `kubeclaw-admin task list --capability` and `task tree` show them.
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
use kubeclaw_capability_sdk::{
    AgentRuns, GatewayError, ListTasks, RunView, StartRun, TaskDelegation, Tasks,
};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "tsv-alice";
const CHANNEL: &str = "tsv-alice-http";
/// The channel-native identity the fixture links to every seeded user (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "tsv-admin";
const ADMIN_PW: &str = "tsv-admin-password-1";
/// The operator of the tree control case: a role with `read admin:tasks` only, bound to a local user.
const READER: &str = "tsv-task-reader";
const READER_PW: &str = "tsv-task-reader-password-1";
const READER_ROLE: &str = "tsv-task-reader-role";
/// The capability name of the second capability's task row.
const OTHER_CAPABILITY: &str = "tsv-other";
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
            format!("DELETE FROM role_binding WHERE role_id IN (SELECT id FROM role WHERE name = '{READER_ROLE}')"),
            format!("DELETE FROM role WHERE name = '{READER_ROLE}'"),
            format!("DELETE FROM \"user\" WHERE username = '{READER}'"),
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

    /// `GET /v1/tasks?<query>` with the worker's token: the answer as JSON; the status must be 200.
    fn list_json(&self, query: &str) -> Result<Value> {
        let path = if query.is_empty() {
            "/v1/tasks".to_string()
        } else {
            format!("/v1/tasks?{query}")
        };
        let (status, body) =
            gateway_get_via_broker(self.broker_pf.local_port, &path, &self.svc_echo)?;
        ensure!(status == 200, "GET {path}: {status} {body}");
        serde_json::from_str(&body).with_context(|| format!("the list was not JSON: {body}"))
    }

    /// The external ids of a list answer, in order.
    fn list_ids(page: &Value) -> Vec<String> {
        page["items"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|i| i["external_id"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Cancels a task as its user, in the conversation that started it.
    fn cancel(&self, p: &Parent) -> Result<()> {
        let reply = self.adapter.say(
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
        Ok(())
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

/// Two tasks started through chat turns are listed as running, newest first; the user cancels one and it lists as cancelled; a page of
/// one carries a cursor that yields the other.
#[test]
fn a_capability_lists_its_running_tasks_after_a_restart() -> Result<()> {
    let w = World::new()?;
    let first = w.start_task("list-a")?;
    let second = w.start_task("list-b")?;

    // The worker holds no state: the list is one read of the database through the data plane.
    let running = World::list_ids(&w.list_json("status=running")?);
    let pos = |ext: &str| running.iter().position(|e| e == ext);
    ensure!(
        pos(&first.ext).is_some() && pos(&second.ext).is_some(),
        "both running tasks are listed: {running:?}"
    );
    ensure!(
        pos(&second.ext) < pos(&first.ext),
        "the newer task lists first: {running:?}"
    );

    // Page walk: one item per page, following the cursor, until both are seen (newer first).
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..60 {
        let query = match &cursor {
            Some(c) => format!("status=running&limit=1&cursor={c}"),
            None => "status=running&limit=1".to_string(),
        };
        let page = w.list_json(&query)?;
        let ids = World::list_ids(&page);
        ensure!(ids.len() == 1, "a page of limit=1 holds one item: {page}");
        seen.push(ids[0].clone());
        cursor = page["next_cursor"].as_str().map(str::to_owned);
        if (seen.contains(&first.ext) && seen.contains(&second.ext)) || cursor.is_none() {
            break;
        }
    }
    ensure!(
        seen.contains(&first.ext) && seen.contains(&second.ext),
        "the page walk yields both tasks: {seen:?}"
    );
    ensure!(
        seen.iter().position(|e| *e == second.ext) < seen.iter().position(|e| *e == first.ext),
        "the walk is newest first: {seen:?}"
    );

    // The user cancels the first: it leaves the running list and appears under cancelled.
    w.cancel(&first)?;
    let running = World::list_ids(&w.list_json("status=running")?);
    ensure!(
        !running.contains(&first.ext) && running.contains(&second.ext),
        "after the cancel only the second is running: {running:?}"
    );
    let cancelled = w.list_json("status=cancelled")?;
    ensure!(
        World::list_ids(&cancelled).contains(&first.ext),
        "the cancelled task lists under cancelled: {cancelled}"
    );
    let item = cancelled["items"]
        .as_array()
        .and_then(|a| a.iter().find(|i| i["external_id"] == first.ext))
        .context("the cancelled item")?;
    ensure!(
        item["status"] == "cancelled"
            && item["end_reason"] == "cancelled"
            && item["actor"] == "user",
        "the listed item is the read's object: {item}"
    );
    w.complete(&second)?;
    Ok(())
}

/// A task row of a second capability in the same conversation is absent from the first capability's list.
#[test]
fn the_list_never_shows_another_capabilitys_task() -> Result<()> {
    let w = World::new()?;
    let mine = w.start_task("own")?;
    let other_ext = unique(&format!("{EXT_PREFIX}other"));
    psql_scalar(&format!(
        "INSERT INTO task (source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
         conversation_id, origin_turn_id, description, deadline_at) \
         SELECT source, '{OTHER_CAPABILITY}', '{other_ext}', lower('{other_ext}'), principal, channel_instance_id, conversation_ref, \
         conversation_id, origin_turn_id, description, now() + interval '1 hour' FROM task WHERE id = '{}'",
        mine.id
    ))?;
    let other_status = psql_scalar(&format!(
        "SELECT status FROM task WHERE capability = '{OTHER_CAPABILITY}' AND external_id = '{other_ext}'"
    ))?;
    ensure!(
        other_status == "running",
        "the second capability's task row exists: {other_status:?}"
    );

    let ids = World::list_ids(&w.list_json("limit=500")?);
    ensure!(
        ids.contains(&mine.ext),
        "the capability's own task is listed: {ids:?}"
    );
    ensure!(
        !ids.contains(&other_ext),
        "another capability's task is never listed: {ids:?}"
    );
    let (status, body) = w.read(&other_ext)?;
    ensure!(
        status == 404 && body.is_empty(),
        "nor can it be read: {status} {body}"
    );
    w.complete(&mine)?;
    Ok(())
}

/// An id from the list is read and extended through the SDK client, and the list shows the new deadline.
#[test]
fn a_listed_task_can_be_read_and_extended() -> Result<()> {
    let w = World::new()?;
    let p = w.start_task("sdk")?;
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .pool_max_idle_per_host(0)
        .timeout(Duration::from_secs(30))
        .build()
        .context("an async reqwest client")?;
    let tasks = Tasks::new(http, w.gateway_url(), w.svc_echo.clone());
    let rt = runtime()?;

    let mut query = ListTasks::default();
    query.status = Some("running".to_string());
    query.limit = Some(500);
    let page = rt
        .block_on(tasks.list(&query))
        .map_err(|e| anyhow::anyhow!("listing: {e}"))?;
    let listed = page
        .items
        .iter()
        .find(|t| t.external_id == p.ext)
        .context("the started task is in the running list")?;
    ensure!(
        listed.is_running() && !listed.is_over(),
        "the listed state: {listed:?}"
    );

    let read = rt
        .block_on(tasks.get(&listed.external_id))
        .map_err(|e| anyhow::anyhow!("reading: {e}"))?;
    ensure!(
        read.external_id == listed.external_id && read.deadline_at == listed.deadline_at,
        "the read equals the listed item: {read:?} vs {listed:?}"
    );

    let extended = rt
        .block_on(tasks.extend(&p.ext, (START_DEADLINE * 2) as u64))
        .map_err(|e| anyhow::anyhow!("extending: {e}"))?;
    let after = rt
        .block_on(tasks.list(&query))
        .map_err(|e| anyhow::anyhow!("listing again: {e}"))?;
    let now_listed = after
        .items
        .iter()
        .find(|t| t.external_id == p.ext)
        .context("the task is still listed")?;
    ensure!(
        now_listed.deadline_at == extended && extended != listed.deadline_at,
        "the list shows the new deadline: {} then {}",
        listed.deadline_at,
        now_listed.deadline_at
    );

    match rt.block_on(tasks.get(&unique(&format!("{EXT_PREFIX}nobody")))) {
        Err(GatewayError::NotFound) => {}
        other => bail!("an unknown id is NotFound: {other:?}"),
    }
    w.complete(&p)?;
    Ok(())
}

/// `kubeclaw-admin task list --capability echo --status running` lists the task; `task tree <id>` shows the child run and its progress
/// note; an operator with `read admin:tasks` but not `read admin:agent_runs` gets core's 403 from `task tree`.
#[test]
fn the_cli_prints_the_tree_and_the_capability_filtered_list() -> Result<()> {
    let w = World::new()?;
    let p = w.start_task("cli")?;
    let note = "tsv cli note";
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
    let engine = Engine::new(&w.gateway_url(), &w.svc_echo, &p.ext);
    let rt = runtime()?;
    let run = rt
        .block_on(engine.start("tsv cli child run", &format!("{}:child", p.ext)))
        .map_err(|e| anyhow::anyhow!("starting the child run: {e}"))?;

    let listed = w.admin.json(&[
        "task",
        "list",
        "--capability",
        "echo",
        "--status",
        "running",
    ])?;
    ensure!(
        listed
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| r["id"] == p.id)),
        "the capability-filtered list shows the task: {listed}"
    );
    let none = w
        .admin
        .json(&["task", "list", "--capability", "tsv_nobody"])?;
    ensure!(
        none.as_array().is_some_and(Vec::is_empty),
        "an unknown capability lists nothing: {none}"
    );

    let tree = wait_for(
        "task tree to list the child run",
        || "no child yet".to_string(),
        || {
            let t = w.admin.json(&["task", "tree", &p.id])?;
            Ok((t["children"].as_array().map(Vec::len) == Some(1)).then_some(t))
        },
    )?;
    ensure!(
        tree["task"]["id"] == p.id
            && tree["task"]["progress"] == note
            && tree["children"][0]["run_id"] == run.id,
        "task tree shows the task, its note and the child run: {tree}"
    );

    // Control: read on admin:tasks without read on admin:agent_runs.
    let role_file =
        std::env::temp_dir().join(format!("kubeclaw-e2e-tsv-role-{}.json", std::process::id()));
    std::fs::write(
        &role_file,
        serde_json::to_vec(&json!({"permissions": [{"verb": "read", "resource": "admin:tasks"}]}))?,
    )?;
    let setup = (|| -> Result<String> {
        let t = w.admin.token.as_str();
        let cli = |args: &[&str], stdin: Option<&str>| {
            run_admin_cli(&w.admin.binary, &w.admin.addr, args, stdin)
        };
        let (ok, _, err) = cli(
            &[
                "role",
                "put",
                READER_ROLE,
                "--file",
                role_file.to_str().unwrap(),
                "--token",
                t,
            ],
            None,
        )?;
        ensure!(ok, "role put failed: {err}");
        let (ok, _, err) = cli(
            &[
                "user",
                "create",
                "--username",
                READER,
                "--password-stdin",
                "--token",
                t,
            ],
            Some(&format!("{READER_PW}\n")),
        )?;
        ensure!(ok, "user create failed: {err}");
        let (ok, _, err) = cli(
            &[
                "binding",
                "create",
                "--role",
                READER_ROLE,
                "--subject-kind",
                "user",
                "--subject",
                READER,
                "--token",
                t,
            ],
            None,
        )?;
        ensure!(ok, "binding create failed: {err}");
        admin_login_waiting_out_throttle(&w.admin.binary, &w.admin.addr, READER, READER_PW)
    })();
    let _ = std::fs::remove_file(&role_file);
    let reader_token = setup?;
    let (ok, _, err) = run_admin_cli(
        &w.admin.binary,
        &w.admin.addr,
        &["task", "tree", &p.id, "--token", &reader_token],
        None,
    )?;
    ensure!(!ok, "task tree without read on admin:agent_runs must fail");
    ensure!(
        err.contains("admin:agent_runs"),
        "the refusal is core's 403 message: {err}"
    );
    let (ok, _, err) = run_admin_cli(
        &w.admin.binary,
        &w.admin.addr,
        &["task", "get", &p.id, "--token", &reader_token],
        None,
    )?;
    ensure!(
        ok,
        "the same operator can still read the task itself: {err}"
    );
    w.complete(&p)?;
    Ok(())
}
