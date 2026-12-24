// e2e/tests/task_target_scope.rs
//
// Per-task target scope and catalog request rules against a real cluster
// (docs/specs/2026-12-24-v2-task-target-scope.md section 11.3, the Part 1 cases).
//
//   * `scoped_run_in_scope_ok_and_out_of_scope_refused`: the echo capability's `start_scoped_run` tool starts a background run of a capability
//     task with a `target_scope` naming the echo upstream only. The run's script calls two registered HTTP tools: `scope_get` (entry
//     `echo-credentialed`, the upstream the scope names) and `scope_get_other` (entry `scope-other`, a second host). The first is answered, the
//     second is refused by the broker with `out_of_scope`, which the egress events list for the run. A second run of the same task, started
//     without a scope, inherits it.
//   * `catalog_path_rules_refuse_with_path_not_allowed`: one catalog entry (`echo-rules`) allows only `GET /get` and `POST /post`. A GET of
//     `/get` is answered; a GET of `/post` (a method the rule does not allow) and a GET of `/get%2Fx` (an encoded slash) are refused with
//     `path_not_allowed`, in the egress events and in the broker's audit line, which never carries the path.
//
// The test process plays the model's user through a channel-http adapter. fake-llm scripts the model: `CALL_TOOL:<name>:<json>` makes a turn call a
// tool, and a run's task text is its script (`CALL_TOOLS:[..]`).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) with the images rebuilt from this branch (migration 0125, the
// coordinator, the broker, capability-echo's `start_scoped_run`) and the catalog patch applied (entries `echo-rules` and `scope-other`; the
// broker and the coordinator read the catalog at start). Run with `--test-threads=1`. Not run on a host without a cluster: this file is
// compiled only there.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const CHANNEL: &str = "tts-http";
const USER: &str = "tts-user";
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "tts-admin";
const ADMIN_PW: &str = "tts-admin-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const IMAGE: &str = "tool-http-get:e2e";
/// The tool whose entry the scope names, the tool whose entry it does not, and the tool over the entry with request rules.
const IN_SCOPE_TOOL: &str = "scope_get";
const OTHER_TOOL: &str = "scope_get_other";
const RULES_TOOL: &str = "rules_get";
const PROFILE: &str = "general";
/// The host of the echo upstream: the one target of the scope.
const UPSTREAM_HOST: &str = "echo-upstream.kubeclaw-e2e.svc.cluster.local";
/// Every parent external id of this suite starts with this (the cleanup keys on it).
const EXT_PREFIX: &str = "tts-";
const BUDGET: Duration = Duration::from_secs(120);

/// Removes this suite's tasks, tools and conversations, pass or fail. Children first (they reference the parent), then parents, then
/// conversations (deleting a conversation cancels its running tasks through a trigger, which a cleanup should not leave behind).
struct Cleanup;

impl Cleanup {
    fn sweep() {
        for sql in [
            format!("DELETE FROM task WHERE source = 'agent' AND parent_task_id IN (SELECT id FROM task WHERE external_id LIKE '{EXT_PREFIX}%')"),
            format!("DELETE FROM task WHERE external_id LIKE '{EXT_PREFIX}%'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM tool_manifest WHERE name IN ('{IN_SCOPE_TOOL}', '{OTHER_TOOL}', '{RULES_TOOL}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("task_target_scope cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

struct TempFile(std::path::PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The seeded cluster state of one test. Field order is drop order: the adapter stops before its port-forward, the cleanup runs last.
struct World {
    adapter: ChannelHttpProcess,
    admin: AdminSession,
    /// `svc:echo`'s service token: the capability's identity, which the echo tool uses to mint the task delegation.
    svc_echo: String,
    _credential: TempFile,
    _coord_pf: PortForward,
    _cleanup: Cleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl World {
    fn new() -> Result<World> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        ensure_control_plane()?;
        Cleanup::sweep();
        let cleanup = Cleanup;
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        background_tasks_configured(&admin)?;
        let tools = format!("{IN_SCOPE_TOOL}:{IMAGE}:echo-credentialed");
        let other = format!("{OTHER_TOOL}:{IMAGE}:scope-other");
        let rules = format!("{RULES_TOOL}:{IMAGE}:echo-rules");
        let uses = format!(
            "echo:{}",
            json!({"tasks": true, "agents": [{"profile": PROFILE, "tools": [IN_SCOPE_TOOL, OTHER_TOOL]}]})
        );
        let credential = seed_e2e_fixture_with_capability_and(
            CHANNEL,
            USER,
            &[
                "capability:echo",
                "tool:kubeclaw/run_agent",
                "agent:general",
                &format!("tool:{IN_SCOPE_TOOL}"),
                &format!("tool:{OTHER_TOOL}"),
                &format!("tool:{RULES_TOOL}"),
            ],
            &[("echo", ECHO_ENDPOINT, &[])],
            &[
                "--capability-uses",
                &uses,
                "--register-tool",
                &tools,
                "--grant-tool",
                IN_SCOPE_TOOL,
                "--register-tool",
                &other,
                "--grant-tool",
                OTHER_TOOL,
                "--register-tool",
                &rules,
                "--grant-tool",
                RULES_TOOL,
            ],
        )?;
        let credential_file = write_temp_credential("tts", &credential);
        let credential_guard = TempFile(credential_file.clone());
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(
            &channel_http_binary()?,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            CHANNEL,
            &credential_file,
        )?;
        let svc_echo = mint_service_token(&admin, "echo")?;
        Ok(World {
            adapter,
            admin,
            svc_echo,
            _credential: credential_guard,
            _coord_pf: coord_pf,
            _cleanup: cleanup,
            _serial: serial,
        })
    }

    /// One model turn calling `echo__slow_task`: the capability task `ext` exists afterwards, running, in a conversation of the user.
    fn start_parent(&self, ext: &str) -> Result<String> {
        let reply = self.adapter.say(
            NATIVE_USER,
            &unique("tts-conv"),
            &format!(
                "CALL_TOOL:echo__slow_task:{}",
                json!({"external_id": ext, "deadline_seconds": 3600, "description": "target scope parent"})
            ),
            &unique("tts-key"),
        )?;
        ensure!(
            reply.contains("started:"),
            "PRECONDITION: the parent task was not registered (reply: {reply}); rebuild the images and re-apply with `cd e2e && ./cluster-up.sh`"
        );
        let id = psql_scalar(&format!(
            "SELECT id FROM task WHERE capability = 'echo' AND external_id = '{ext}'"
        ))?;
        ensure!(!id.is_empty(), "no task row for external_id {ext}");
        Ok(id)
    }

    /// One model turn calling `echo__start_scoped_run`; the answer is the gateway's `<status> <body>`.
    fn start_run(
        &self,
        ext: &str,
        script: &str,
        scope: Option<&Value>,
        key: &str,
    ) -> Result<(u16, Value)> {
        let mut args = json!({
            "external_id": ext,
            "service_token": self.svc_echo,
            "profile": PROFILE,
            "task": script,
            "idempotency_key": key,
        });
        if let Some(scope) = scope {
            args["target_scope"] = scope.clone();
        }
        let reply = self.adapter.say(
            NATIVE_USER,
            &unique("tts-conv"),
            &format!("CALL_TOOL:echo__start_scoped_run:{args}"),
            &unique("tts-key"),
        )?;
        parse_start_answer(&reply)
    }
}

/// The `<status> <json body>` the echo tool returns; a refusal comes back as an error result carrying the same text.
fn parse_start_answer(reply: &str) -> Result<(u16, Value)> {
    let start = reply
        .find(|c: char| c.is_ascii_digit())
        .with_context(|| format!("no status in the start answer: {reply}"))?;
    let rest = &reply[start..];
    let (status, body) = rest
        .split_once(' ')
        .with_context(|| format!("malformed start answer: {reply}"))?;
    let json_start = body.find('{').unwrap_or(body.len());
    Ok((
        status
            .parse()
            .with_context(|| format!("status of the start answer: {reply}"))?,
        serde_json::from_str(&body[json_start..]).unwrap_or(Value::Null),
    ))
}

/// Polls until `agent_run` `id` is terminal (not pending, running or waiting).
fn wait_run_terminal(id: &str) -> Result<String> {
    wait_until(
        &format!("the run {id} to end"),
        BUDGET,
        Duration::from_millis(500),
        || {
            let status = psql_scalar(&format!("SELECT status FROM agent_run WHERE id = '{id}'"))?;
            Ok(
                (!["", "pending", "running", "waiting"].contains(&status.as_str()))
                    .then_some(status),
            )
        },
        || {
            format!(
                "status: {:?}",
                psql_scalar(&format!("SELECT status FROM agent_run WHERE id = '{id}'"))
            )
        },
    )
}

/// The egress events of `reason` attributed to the run `run_id`.
fn run_events(admin: &AdminSession, run_id: &str, reason: &str) -> Result<Vec<Value>> {
    let body: Value = reqwest::blocking::Client::new()
        .get(format!(
            "{}/admin/egress-events?reason={reason}",
            admin.addr
        ))
        .bearer_auth(&admin.token)
        .timeout(Duration::from_secs(20))
        .send()
        .context("GET /admin/egress-events")?
        .error_for_status()?
        .json()?;
    Ok(body["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row["agent_run_id"] == run_id)
        .collect())
}

/// The scope of the run script: the in-scope tool first, then the other host's tool.
fn two_call_script() -> String {
    format!(
        "CALL_TOOLS:{}",
        json!([
            {"name": IN_SCOPE_TOOL, "input": {"path": "/get"}},
            {"name": OTHER_TOOL, "input": {"path": "/"}},
        ])
    )
}

#[test]
fn scoped_run_in_scope_ok_and_out_of_scope_refused() -> Result<()> {
    let w = World::new()?;
    let ext = unique(&format!("{EXT_PREFIX}scoped"));
    let parent = w.start_parent(&ext)?;
    let scope = json!({"targets": [{"host": UPSTREAM_HOST, "ports": [8080]}]});

    // The first start sets the scope: 202, the run view echoes the canonical scope and the root.
    let (status, view) =
        w.start_run(&ext, &two_call_script(), Some(&scope), &format!("{ext}:0"))?;
    ensure!(status == 202, "the scoped start: {status} {view}");
    let run_id = view["id"].as_str().context("no run id")?.to_string();
    ensure!(
        view["target_scope"]["task_id"] == parent.as_str(),
        "the scope root is the parent task: {view}"
    );
    ensure!(
        view["target_scope"]["targets"][0]["host"] == UPSTREAM_HOST,
        "the canonical scope is echoed: {view}"
    );
    ensure!(
        psql_scalar(&format!(
            "SELECT target_scope_root::text FROM task WHERE id = '{parent}'"
        ))? == parent,
        "the scope is stored on the parent task"
    );

    // The run ends; the broker refused the second host with `out_of_scope`, listed against this run.
    wait_run_terminal(&run_id)?;
    let events = wait_until(
        "the out_of_scope egress event of the run",
        BUDGET,
        Duration::from_millis(500),
        || {
            let rows = run_events(&w.admin, &run_id, "out_of_scope")?;
            Ok((!rows.is_empty()).then_some(rows))
        },
        || format!("{:?}", run_events(&w.admin, &run_id, "out_of_scope")),
    )?;
    ensure!(
        events.len() == 1,
        "exactly one out_of_scope row: {events:?}"
    );
    ensure!(
        events[0]["tool"] == OTHER_TOOL,
        "the refused tool: {}",
        events[0]
    );
    ensure!(
        events[0]["entry"] == "scope-other",
        "the refused entry: {}",
        events[0]
    );
    // The in-scope call was answered: no event names it.
    ensure!(
        run_events(&w.admin, &run_id, "path_not_allowed")?.is_empty(),
        "the in-scope call produced a refusal"
    );

    // A second run of the same task without a scope inherits it (and is refused out of scope the same way).
    let (status, second) = w.start_run(&ext, &two_call_script(), None, &format!("{ext}:1"))?;
    ensure!(status == 202, "the second start: {status} {second}");
    ensure!(
        second["target_scope"] == view["target_scope"],
        "the second run inherits the scope: {second}"
    );
    let second_id = second["id"].as_str().context("no run id")?.to_string();
    wait_run_terminal(&second_id)?;
    wait_until(
        "the out_of_scope event of the second run",
        BUDGET,
        Duration::from_millis(500),
        || Ok((!run_events(&w.admin, &second_id, "out_of_scope")?.is_empty()).then_some(())),
        || format!("{:?}", run_events(&w.admin, &second_id, "out_of_scope")),
    )?;

    // A different scope on the same task is refused and writes nothing.
    let other = json!({"targets": [{"host": "other.example.test"}]});
    let (status, refused) =
        w.start_run(&ext, &two_call_script(), Some(&other), &format!("{ext}:2"))?;
    ensure!(status == 409, "a different scope: {status} {refused}");
    ensure!(
        psql_scalar(&format!(
            "SELECT count(*) FROM task WHERE parent_task_id = '{parent}'"
        ))? == "2",
        "a refused start created a task"
    );
    Ok(())
}

/// The broker's audit lines for `reason=path_not_allowed`, newest last.
fn path_audit_lines() -> Result<Vec<String>> {
    Ok(strip_ansi_codes(&deployment_logs("broker")?)
        .lines()
        .filter(|l| l.contains("kubeclaw-broker: audit") && l.contains("reason=path_not_allowed"))
        .map(str::to_string)
        .collect())
}

#[test]
fn catalog_path_rules_refuse_with_path_not_allowed() -> Result<()> {
    let w = World::new()?;
    let call = |path: &str| -> Result<(String, String)> {
        let conv = unique("tts-conv");
        let reply = w.adapter.say(
            NATIVE_USER,
            &conv,
            &format!("CALL_TOOL:{RULES_TOOL}:{}", json!({ "path": path })),
            &unique("tts-key"),
        )?;
        let turn = psql_scalar(&format!(
            "SELECT id FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' ORDER BY created_at DESC LIMIT 1"
        ))?;
        Ok((turn.trim().to_string(), reply))
    };
    let events = |turn: &str| -> Result<Vec<Value>> {
        let body: Value = reqwest::blocking::Client::new()
            .get(format!("{}/admin/egress-events?turn={turn}", w.admin.addr))
            .bearer_auth(&w.admin.token)
            .timeout(Duration::from_secs(20))
            .send()
            .context("GET /admin/egress-events")?
            .error_for_status()?
            .json()?;
        Ok(body["items"].as_array().cloned().unwrap_or_default())
    };

    // Control: the allowed method and path is answered and leaves no event.
    let (control_turn, reply) = call("/get")?;
    ensure!(
        reply.contains("\"headers\""),
        "the allowed request was not answered: {reply}"
    );
    ensure!(
        events(&control_turn)?.is_empty(),
        "an allowed request produced events"
    );

    // A path the allow list has no GET rule for (a denied method), and an encoded slash.
    for (path, rule_prefix) in [("/post", "allow-miss"), ("/get%2Fx", "hygiene:")] {
        let before = path_audit_lines()?.len();
        let (turn, reply) = call(path)?;
        ensure!(
            !reply.contains("\"headers\""),
            "{path} was answered although the entry's rules refuse it: {reply}"
        );
        let rows = wait_until(
            &format!("the path_not_allowed event for {path}"),
            Duration::from_secs(30),
            Duration::from_millis(500),
            || {
                let rows = events(&turn)?;
                Ok((!rows.is_empty()).then_some(rows))
            },
            || format!("{:?}", events(&turn)),
        )?;
        ensure!(rows.len() == 1, "one row for {path}: {rows:?}");
        ensure!(
            rows[0]["reason"] == "path_not_allowed",
            "reason: {}",
            rows[0]
        );
        ensure!(rows[0]["entry"] == "echo-rules", "entry: {}", rows[0]);
        ensure!(rows[0]["tool"] == RULES_TOOL, "tool: {}", rows[0]);
        // The audit line names the layer and the rule, never the path.
        wait_for_a_new_matching_log_line(
            "broker",
            before,
            |l| {
                l.contains("kubeclaw-broker: audit")
                    && l.contains("reason=path_not_allowed")
                    && l.contains("layer=catalog")
                    && l.contains(&format!("rule={rule_prefix}"))
            },
            Duration::from_secs(20),
        )?;
        let lines = path_audit_lines()?;
        ensure!(
            lines
                .iter()
                .all(|l| !l.contains("%2F") && !l.contains("/post") && !l.contains("/get/")),
            "an audit line carries a path: {lines:?}"
        );
    }
    Ok(())
}
