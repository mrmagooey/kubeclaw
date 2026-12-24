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
/// The Secret that hands the echo pod its own service token (read by `start_scoped_run` from the pod environment).
const TOKEN_SECRET: &str = "echo-service-token";
/// The fixed note the coordinator appends to a refused call's result (the phrases of `egress_tag`).
const OUT_OF_SCOPE_NOTE: &str = "destination outside the task's target scope";
const PATH_NOTE: &str = "request not allowed by path rules";
/// Every parent external id of this suite starts with this (the cleanup keys on it).
const EXT_PREFIX: &str = "tts-";
const BUDGET: Duration = Duration::from_secs(120);

/// Removes this suite's tasks, tools and conversations, pass or fail. Children first (they reference the parent), then parents, then
/// conversations (deleting a conversation cancels its running tasks through a trigger, which a cleanup should not leave behind).
struct Cleanup;

impl Cleanup {
    fn sweep() {
        if let Err(e) = kubectl(&[
            "-n",
            NAMESPACE,
            "delete",
            "secret",
            TOKEN_SECRET,
            "--ignore-not-found",
        ]) {
            eprintln!("task_target_scope cleanup failed (delete secret): {e:#}");
        }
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
        // The echo pod reads its own service token from this Secret (an optional env source, read at start): create it, restart the pod.
        let svc_echo = mint_service_token(&admin, "echo")?;
        kubectl_apply(&format!(
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: {TOKEN_SECRET}\ntype: Opaque\nstringData:\n  token: \"{svc_echo}\"\n"
        ))?;
        kubectl(&[
            "-n",
            NAMESPACE,
            "rollout",
            "restart",
            "deployment/capability-echo",
        ])?;
        ensure!(
            wait_for_deployment("capability-echo", Duration::from_secs(180))
                == RolloutOutcome::Ready,
            "HARNESS_BROKEN: deployment/capability-echo did not become Ready after the restart"
        );
        Ok(World {
            adapter,
            admin,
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

/// The `<status> <json body>` the echo tool returns, found in the reply as three digits that start a word and are followed by ` {`.
fn parse_start_answer(reply: &str) -> Result<(u16, Value)> {
    let bytes = reply.as_bytes();
    for at in 0..bytes.len().saturating_sub(5) {
        let word_start = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        if word_start
            && bytes[at..at + 3].iter().all(u8::is_ascii_digit)
            && &bytes[at + 3..at + 5] == b" {"
        {
            let status: u16 = reply[at..at + 3].parse()?;
            let mut stream =
                serde_json::Deserializer::from_str(&reply[at + 4..]).into_iter::<Value>();
            let body = stream.next().and_then(Result::ok).unwrap_or(Value::Null);
            return Ok((status, body));
        }
    }
    anyhow::bail!("no `<status> {{body}}` in the start answer: {reply}")
}

/// The stored tool results of a background run, `(tool name, text)` in order (the run's transcript, `agent_run_message`).
fn run_tool_results(run_id: &str) -> Result<Vec<(String, String)>> {
    let out = psql_scalar(&format!(
        "SELECT coalesce(string_agg(role || E'\\t' || content::text, E'\\n' ORDER BY seq), '') FROM agent_run_message WHERE run_id = '{run_id}'"
    ))?;
    let mut names = std::collections::HashMap::new();
    let mut results = Vec::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let (role, content) = line
            .split_once('\t')
            .context("a transcript row without a role")?;
        let blocks: Value =
            serde_json::from_str(content).context("transcript content is not JSON")?;
        for b in blocks.as_array().cloned().unwrap_or_default() {
            if role == "assistant" && b["type"] == "tool_use" {
                names.insert(
                    b["id"].as_str().unwrap_or_default().to_string(),
                    b["name"].as_str().unwrap_or_default().to_string(),
                );
            } else if b["type"] == "tool_result" {
                let text = match &b["content"] {
                    Value::String(t) => t.clone(),
                    Value::Array(parts) => parts
                        .iter()
                        .filter_map(|p| p["text"].as_str())
                        .collect::<Vec<_>>()
                        .join(""),
                    other => other.to_string(),
                };
                let id = b["tool_use_id"].as_str().unwrap_or_default();
                results.push((names.get(id).cloned().unwrap_or_default(), text));
            }
        }
    }
    Ok(results)
}

/// The stored tool-result texts of a conversation of this suite's channel.
fn conversation_tool_results(conv: &str) -> Result<Vec<String>> {
    let out = psql_scalar(&format!(
        "SELECT coalesce(string_agg(m.content::text, E'\\n' ORDER BY m.id), '') FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv}' AND m.role = 'tool'"
    ))?;
    let mut texts = Vec::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let blocks: Value =
            serde_json::from_str(line).context("tool message content is not JSON")?;
        for b in blocks.as_array().cloned().unwrap_or_default() {
            if b["type"] != "tool_result" {
                continue;
            }
            texts.push(match &b["content"] {
                Value::String(t) => t.clone(),
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join(""),
                other => other.to_string(),
            });
        }
    }
    Ok(texts)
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

/// What a run of `two_call_script` must show: it completed, the in-scope call was answered with the upstream's body and has no egress
/// event, and the other host's call was refused (event, and the fixed note in the stored result).
fn check_two_call_run(w: &World, run_id: &str) -> Result<()> {
    let status = wait_run_terminal(run_id)?;
    ensure!(
        status == "completed",
        "run {run_id} ended {status}, not completed"
    );
    let events = wait_until(
        "the out_of_scope egress event of the run",
        BUDGET,
        Duration::from_millis(500),
        || {
            let rows = run_events(&w.admin, run_id, "out_of_scope")?;
            Ok((!rows.is_empty()).then_some(rows))
        },
        || format!("{:?}", run_events(&w.admin, run_id, "out_of_scope")),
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
    // The in-scope call: no egress event of any reason is attributed to it.
    let in_scope = run_events_of_tool(&w.admin, run_id, IN_SCOPE_TOOL)?;
    ensure!(
        in_scope.is_empty(),
        "the in-scope call produced egress events: {in_scope:?}"
    );
    let results = run_tool_results(run_id)?;
    let text_of = |tool: &str| {
        results
            .iter()
            .find(|(n, _)| n == tool)
            .map(|(_, t)| t.clone())
    };
    let answered = text_of(IN_SCOPE_TOOL)
        .with_context(|| format!("no stored result for {IN_SCOPE_TOOL}: {results:?}"))?;
    ensure!(
        answered.contains("\"headers\""),
        "the in-scope call was not answered by the upstream: {answered}"
    );
    ensure!(
        !answered.contains("refused"),
        "the in-scope result carries a refusal: {answered}"
    );
    let refused = text_of(OTHER_TOOL)
        .with_context(|| format!("no stored result for {OTHER_TOOL}: {results:?}"))?;
    ensure!(
        refused.contains(OUT_OF_SCOPE_NOTE),
        "the refused call's stored result lacks the out-of-scope note: {refused}"
    );
    Ok(())
}

/// Every egress event (any reason) of `tool` attributed to the run.
fn run_events_of_tool(admin: &AdminSession, run_id: &str, tool: &str) -> Result<Vec<Value>> {
    let body: Value = reqwest::blocking::Client::new()
        .get(format!("{}/admin/egress-events?tool={tool}", admin.addr))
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

    // The run completed; the in-scope call was answered, the other host's call was refused out of scope.
    check_two_call_run(&w, &run_id)?;

    // Control without a scope: the same tool of the other host, called from an ordinary turn, is answered, so the refusal above comes from
    // the scope and not from the entry.
    let conv = unique("tts-conv");
    let reply = w.adapter.say(
        NATIVE_USER,
        &conv,
        &format!("CALL_TOOL:{OTHER_TOOL}:{}", json!({"path": "/"})),
        &unique("tts-key"),
    )?;
    let turn = psql_scalar(&format!(
        "SELECT id FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' ORDER BY created_at DESC LIMIT 1"
    ))?;
    let control = conversation_tool_results(&conv)?.join("\n");
    ensure!(
        !control.contains("outbound connections were refused")
            && !reply.contains("outbound connections were refused"),
        "the unscoped control was refused: {control} / {reply}"
    );
    let control_events: Vec<Value> = reqwest::blocking::Client::new()
        .get(format!(
            "{}/admin/egress-events?turn={}",
            w.admin.addr,
            turn.trim()
        ))
        .bearer_auth(&w.admin.token)
        .timeout(Duration::from_secs(20))
        .send()?
        .error_for_status()?
        .json::<Value>()?["items"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        control_events.is_empty(),
        "the unscoped control produced egress events: {control_events:?}"
    );

    // A second run of the same task without a scope inherits it (and is refused out of scope the same way).
    let (status, second) = w.start_run(&ext, &two_call_script(), None, &format!("{ext}:1"))?;
    ensure!(status == 202, "the second start: {status} {second}");
    ensure!(
        second["target_scope"] == view["target_scope"],
        "the second run inherits the scope: {second}"
    );
    let second_id = second["id"].as_str().context("no run id")?.to_string();
    check_two_call_run(&w, &second_id)?;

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
    let call = |path: &str| -> Result<(String, String, String)> {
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
        Ok((turn.trim().to_string(), reply, conv))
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
    let (control_turn, reply, control_conv) = call("/get")?;
    ensure!(
        reply.contains("\"headers\"")
            || conversation_tool_results(&control_conv)?
                .iter()
                .any(|t| t.contains("\"headers\"")),
        "the allowed request was not answered: {reply}"
    );
    ensure!(
        events(&control_turn)?.is_empty(),
        "an allowed request produced events"
    );

    // A path the allow list has no GET rule for (a denied method), and an encoded slash.
    for (path, rule_prefix) in [("/post", "allow-miss"), ("/get%2Fx", "hygiene:")] {
        let before = path_audit_lines()?.len();
        let (turn, reply, conv) = call(path)?;
        ensure!(
            !reply.contains("\"headers\""),
            "{path} was answered although the entry's rules refuse it: {reply}"
        );
        // The refusal marker: the stored result of the refused call carries the fixed note for a path-rule refusal.
        let stored = wait_until(
            &format!("the refusal note in the stored result for {path}"),
            Duration::from_secs(30),
            Duration::from_millis(500),
            || {
                let texts = conversation_tool_results(&conv)?;
                Ok(texts.iter().any(|t| t.contains(PATH_NOTE)).then_some(texts))
            },
            || format!("{:?}", conversation_tool_results(&conv)),
        )?;
        ensure!(
            stored.iter().all(|t| !t.contains("\"headers\"")),
            "{path}: a stored result carries the upstream body: {stored:?}"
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
