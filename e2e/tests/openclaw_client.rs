// e2e/tests/openclaw_client.rs
//
// OpenClaw as a client of KubeClaw: OpenClaw (the real `openclaw` CLI, pinned in e2e/openclaw/package.json) keeps its own agent
// loop and its own model, and hands governed tool execution to KubeClaw through the agent-run API. KubeClaw is its sandboxed
// backend: what may run is decided by the API key's user and the API channel's ceiling role, an approval-gated tool parks the run
// for its owner, and every call is a Job behind the broker.
//
//   the test (the person)  --prompt-->  `openclaw agent exec`  (OpenClaw's loop, one embedded turn per step)
//   OpenClaw's model        = e2e/openclaw/model-shim.mjs -> the cluster's fake-llm (a prompt is the model's script:
//                             `CALL_TOOL:kubeclaw_run:{"task": ...}`; the shim only removes OpenClaw's message envelope)
//   OpenClaw's tool         = e2e/openclaw/plugin (`kubeclaw_run`, `kubeclaw_run_status`): `POST /v1/agent-runs` with an API key,
//                             then `GET /v1/agent-runs/:id?wait=` to the end
//   KubeClaw                = the real coordinator, broker and tool Jobs; the run's own model is fake-llm too, scripted by the
//                             run's task text (`CALL_TOOL:http_get:{...}`), as in subagents.rs
//
// OpenClaw's local execution tools are denied in its config, so KubeClaw is the only way this OpenClaw can execute anything.
//
// IGNORED BY DEFAULT: it needs OpenClaw from the npm registry (about 660 MB installed), which the gate's hosts do not have.
//
//   cd e2e/openclaw && npm ci
//   cd e2e && cargo test --test openclaw_client -- --ignored --test-threads=1
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) with `KUBECLAW_AGENT_RUN_API=true` (the e2e overlay
// sets it), node 24.22.1+ on PATH, and `--test-threads=1`. OpenClaw runs with a temporary HOME, so nothing of the developer's own
// OpenClaw install is read or written.
//
// Shared state, as in agent_run_api.rs and journeys_interfaces.rs: the system channel `kubeclaw-api` gets a ceiling role for the
// test and is put back afterwards; `journey_gated` is `tool-http-get` under a name only the journey files use.
mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

const ADMIN: &str = "journey-admin";
const ADMIN_PW: &str = "journey-admin-password-1";
const USER: &str = "openclaw-integration";
const USER_PW: &str = "openclaw-integration-password-1";
const SEED_INSTANCE: &str = "openclaw-seed";
const API_INSTANCE: &str = "kubeclaw-api";
const ROLE: &str = "openclaw-api-runner";
const GATED: &str = "journey_gated";
const BUDGET: Duration = Duration::from_secs(120);

fn fetch(tool: &str, marker: &str) -> String {
    format!("CALL_TOOL:{tool}:{{\"path\":\"/get?m={marker}\"}}")
}

/// The prompt that makes OpenClaw's model call `kubeclaw_run` with `args`.
fn ask_for_run(args: Value) -> String {
    format!("CALL_TOOL:kubeclaw_run:{args}")
}

fn op(admin: &AdminSession, args: &[&str], stdin: Option<&str>) -> Result<String> {
    let mut full = args.to_vec();
    full.extend(["--token", &admin.token]);
    let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &full, stdin)?;
    ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
    Ok(out)
}

fn op_file(admin: &AdminSession, args: &[&str], body: &Value) -> Result<String> {
    let path = std::env::temp_dir().join(format!("{}.json", unique("openclaw-e2e")));
    std::fs::write(&path, body.to_string())?;
    let mut full = args.to_vec();
    full.extend(["--file", path.to_str().unwrap()]);
    let out = op(admin, &full, None);
    let _ = std::fs::remove_file(&path);
    out
}

fn api_instance_body(original: &Value, ceiling_role: Option<&str>) -> Value {
    let mut body = json!({"id": API_INSTANCE, "type": "api", "config": original["config"].clone()});
    for key in ["system_prompt", "conversation_retention_days"] {
        if !original[key].is_null() {
            body[key] = original[key].clone();
        }
    }
    if let Some(role) = ceiling_role {
        body["ceiling_role"] = json!(role);
    }
    body
}

fn sweep() {
    for sql in [
        format!("UPDATE tool_manifest SET requires_approval = false WHERE name = '{GATED}'"),
        format!(
            "DELETE FROM conversation WHERE channel_instance_id = '{API_INSTANCE}' AND owner_principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"
        ),
        format!("DELETE FROM task WHERE source = 'agent' AND principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
        format!("DELETE FROM admin_api_key WHERE user_id IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("openclaw_client cleanup failed ({sql}): {e:#}");
        }
    }
}

/// Puts `kubeclaw-api` back as it was, removes the test's role and rows.
struct Backend {
    admin: AdminSession,
    original: Value,
}

impl Drop for Backend {
    fn drop(&mut self) {
        let restore = api_instance_body(
            &self.original,
            self.original["ceiling_role"]
                .as_str()
                .filter(|r| *r != ROLE),
        );
        if let Err(e) = op_file(&self.admin, &["channel-instance", "put"], &restore) {
            eprintln!("openclaw_client cleanup: restoring {API_INSTANCE} failed: {e:#}");
        }
        let _ = op(&self.admin, &["role", "delete", ROLE], None);
        sweep();
    }
}

/// A child process killed when dropped.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// OpenClaw, installed under e2e/openclaw, with a temporary HOME and a config that points its model at the shim and loads the plugin.
struct OpenClaw {
    cli: PathBuf,
    home: PathBuf,
    config: PathBuf,
    workspace: PathBuf,
    kubeclaw_url: String,
    _shim: Killed,
    _fake_llm: PortForward,
}

impl OpenClaw {
    fn start(kubeclaw_url: &str) -> Result<OpenClaw> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("openclaw");
        let cli = dir.join("node_modules/openclaw/openclaw.mjs");
        ensure!(
            cli.exists(),
            "PRECONDITION: OpenClaw is not installed ({} is missing): run `cd e2e/openclaw && npm ci`",
            cli.display()
        );
        let home = std::env::temp_dir().join(unique("openclaw-home"));
        let workspace = home.join("workspace");
        std::fs::create_dir_all(&workspace)?;

        // OpenClaw's own model: the shim in front of the cluster's fake-llm.
        let fake_llm = PortForward::start("fake-llm", 8080)?;
        let shim_port = free_port();
        let mut shim = Command::new("node")
            .arg(dir.join("model-shim.mjs"))
            .arg(shim_port.to_string())
            .arg(format!("http://127.0.0.1:{}", fake_llm.local_port))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("starting the model shim (is node on PATH?)")?;
        let mut ready = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(shim.stdout.take().context("shim stdout")?),
            &mut ready,
        )?;
        let shim = Killed(shim);
        ensure!(
            ready.starts_with("SHIM_READY"),
            "the model shim did not start: {ready:?}"
        );

        // Tool search off and the two tools allow-listed, so the model is offered them directly; OpenClaw's own ways to execute or
        // change anything on this host are denied.
        let config = home.join("openclaw.json");
        std::fs::write(
            &config,
            json!({
                "agents": {"defaults": {"model": {"primary": "scripted/fake-chat-1"}}},
                "models": {"providers": {"scripted": {
                    "baseUrl": format!("http://127.0.0.1:{shim_port}/v1"),
                    "api": "openai-completions",
                    "auth": "none",
                    "models": [{"id": "fake-chat-1", "name": "scripted"}],
                }}},
                "tools": {
                    "toolSearch": false,
                    "alsoAllow": ["kubeclaw_run", "kubeclaw_run_status"],
                    "deny": ["exec", "process", "terminal", "apply_patch", "write", "edit", "web_fetch"],
                },
            })
            .to_string(),
        )?;
        let oc = OpenClaw {
            cli,
            home,
            config,
            workspace,
            kubeclaw_url: kubeclaw_url.to_string(),
            _shim: shim,
            _fake_llm: fake_llm,
        };
        // A local plugin is installed explicitly, with its capabilities accepted, before OpenClaw will load it.
        let plugin = dir.join("plugin");
        let out = oc
            .command(None)
            .args([
                "plugins",
                "install",
                "--link",
                "--force",
                "--accept-capabilities",
            ])
            .arg(&plugin)
            .output()
            .context("openclaw plugins install")?;
        ensure!(
            out.status.success(),
            "openclaw plugins install failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(oc)
    }

    fn command(&self, api_key: Option<&str>) -> Command {
        let mut cmd = Command::new("node");
        cmd.arg(&self.cli)
            .env("HOME", &self.home)
            .env("OPENCLAW_CONFIG_PATH", &self.config)
            .env("NO_COLOR", "1")
            .env("KUBECLAW_URL", &self.kubeclaw_url)
            .env_remove("KUBECLAW_API_KEY")
            .stdin(Stdio::null());
        if let Some(key) = api_key {
            cmd.env("KUBECLAW_API_KEY", key);
        }
        cmd
    }

    /// One OpenClaw turn (`openclaw agent exec --json`): the JSON envelope it prints.
    fn turn(&self, api_key: &str, prompt: &str) -> Result<Value> {
        let out = self
            .command(Some(api_key))
            .args([
                "agent",
                "exec",
                prompt,
                "--json",
                "--timeout",
                "240",
                "--config",
            ])
            .arg(&self.config)
            .arg("--cwd")
            .arg(&self.workspace)
            .output()
            .context("openclaw agent exec")?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout.find('{').with_context(|| {
            format!(
                "openclaw printed no JSON: {stdout} {}",
                String::from_utf8_lossy(&out.stderr)
            )
        })?;
        serde_json::Deserializer::from_str(&stdout[start..])
            .into_iter::<Value>()
            .next()
            .context("empty JSON")?
            .with_context(|| format!("openclaw's envelope is not JSON: {stdout}"))
    }

    /// One OpenClaw turn that must succeed: the final text OpenClaw gives its user.
    fn ask(&self, api_key: &str, prompt: &str) -> Result<String> {
        let envelope = self.turn(api_key, prompt)?;
        ensure!(
            envelope["ok"] == true,
            "the OpenClaw turn for {prompt:?} failed: {envelope}"
        );
        Ok(envelope["final"].as_str().unwrap_or_default().to_string())
    }
}

impl Drop for OpenClaw {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// The `kubeclaw_run` output OpenClaw's model was given, read back from the model's `tool result received: <output>` reply.
fn run_view(final_text: &str) -> Result<Value> {
    let v = first_json_object(final_text)
        .with_context(|| format!("no tool output in OpenClaw's reply: {final_text:?}"))?;
    ensure!(
        v["id"].is_string() && v["status"].is_string(),
        "not a run view: {v}"
    );
    Ok(v)
}

fn run_row(id: &str, column: &str) -> Result<String> {
    psql_scalar(&format!(
        "SELECT {column} FROM agent_run WHERE task_id = '{id}'"
    ))
}

#[test]
#[ignore = "needs OpenClaw from npm: `cd e2e/openclaw && npm ci`, then run with --ignored"]
fn openclaw_keeps_its_loop_and_runs_governed_tools_through_the_agent_run_api() -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    sweep();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let original: Value = serde_json::from_str(&op(&admin, &["channel-instance", "get", API_INSTANCE], None).with_context(|| {
        format!("the system channel {API_INSTANCE} does not exist: the cluster needs KUBECLAW_AGENT_RUN_API=true (cluster-refresh.sh)")
    })?)?;
    let backend = Backend { admin, original };
    let admin = &backend.admin;

    // ---- KubeClaw side: the integration's user, what it may do, and its keys ----
    seed_e2e_fixture_with_capability_and(
        SEED_INSTANCE,
        USER,
        &["api:agent_runs", "agent:general"],
        &[],
        &[
            "--register-tool",
            "http_get:tool-http-get:e2e:echo-passthrough",
            "--grant-tool",
            "http_get",
            "--register-tool",
            "journey_gated:tool-http-get:e2e:echo-passthrough",
            "--grant-tool",
            GATED,
        ],
    )?;
    psql_scalar(&format!(
        "UPDATE tool_manifest SET requires_approval = true WHERE name = '{GATED}'"
    ))?;
    op_file(
        admin,
        &["role", "put", ROLE],
        &json!({"permissions": [
            {"verb": "invoke", "resource": "api:agent_runs"},
            {"verb": "invoke", "resource": "agent:general"},
            {"verb": "invoke", "resource": "tool:http_get"},
            {"verb": "invoke", "resource": format!("tool:{GATED}")},
            {"verb": "invoke", "resource": "credential:echo-passthrough"},
        ]}),
    )?;
    op(
        admin,
        &[
            "binding",
            "create",
            "--role",
            ROLE,
            "--subject-kind",
            "channel_instance",
            "--subject",
            API_INSTANCE,
        ],
        None,
    )?;
    op_file(
        admin,
        &["channel-instance", "put"],
        &api_instance_body(&backend.original, Some(ROLE)),
    )?;
    let mint = |extra: &[&str], token: &str| -> Result<String> {
        let name = unique("openclaw-key");
        let mut args = vec![
            "api-key",
            "create",
            "--username",
            USER,
            "--name",
            name.as_str(),
        ];
        args.extend_from_slice(extra);
        args.extend(["--token", token]);
        let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &args, None)?;
        ensure!(
            ok && out.trim().starts_with("kcak_"),
            "api-key create {extra:?}: {err}"
        );
        Ok(out.trim().to_string())
    };
    // OpenClaw holds a plain key. The approvals key stays with the person who owns the integration (an approvals key can only be
    // minted by its own user), so OpenClaw cannot approve its own requests.
    let openclaw_key = mint(&[], &admin.token)?;
    op(
        admin,
        &["user", "set-password", "--username", USER],
        Some(&format!("{USER_PW}\n")),
    )?;
    let owner_token = admin_login_waiting_out_throttle(&admin.binary, &admin.addr, USER, USER_PW)?;
    let owner_key = mint(&["--approvals"], &owner_token)?;
    let owner_api =
        |method: reqwest::Method, path: &str, body: Option<Value>| -> Result<(u16, Value)> {
            let mut req = reqwest::blocking::Client::new()
                .request(method, format!("{}{path}", admin.addr))
                .bearer_auth(&owner_key)
                .timeout(Duration::from_secs(40));
            if let Some(b) = body {
                req = req.json(&b);
            }
            let resp = req
                .send()
                .with_context(|| format!("admin listener {path}"))?;
            let status = resp.status().as_u16();
            Ok((status, resp.json().unwrap_or(Value::Null)))
        };
    let user_id = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{USER}'"
    ))?;
    let api_runs = || {
        psql_scalar(&format!(
            "SELECT count(*) FROM agent_run WHERE principal = '{user_id}' AND started_by = 'api'"
        ))
    };

    // ---- OpenClaw side ----
    let openclaw = OpenClaw::start(&admin.addr)?;

    // 1. OpenClaw's own loop works, and it has no local way to execute: the denied `exec` tool is not there for its model.
    // (The scripted model echoes the last user message it was sent, which is the runtime context OpenClaw appends after the
    // person's own message.)
    let hello = openclaw.ask(&openclaw_key, "hello from the person")?;
    ensure!(
        hello.starts_with("echo: OpenClaw runtime context:"),
        "OpenClaw's own turn against its model: {hello:?}"
    );
    let local = openclaw.turn(&openclaw_key, "CALL_TOOL:exec:{\"command\":\"id\"}")?;
    ensure!(
        !local.to_string().contains("uid="),
        "OpenClaw ran a local command although exec is denied: {local}"
    );
    ensure!(api_runs()? == "0", "nothing has reached KubeClaw yet");

    // 2. Governed execution: OpenClaw's model calls `kubeclaw_run`; KubeClaw runs the task's tool as a Job and the output comes
    //    back through OpenClaw's loop to its user.
    let reply = openclaw.ask(
        &openclaw_key,
        &ask_for_run(json!({"task": fetch("http_get", "oc-fetch-1")})),
    )?;
    let run = run_view(&reply)?;
    ensure!(
        run["status"] == "completed"
            && run["is_error"] == false
            && run["result"]
                .as_str()
                .is_some_and(|r| r.contains("oc-fetch-1")),
        "the run's outcome as OpenClaw's model saw it: {run}"
    );
    let id = run["id"].as_str().unwrap_or_default().to_string();
    ensure!(
        run_row(&id, "started_by || '/' || status || '/' || tool_calls")? == "api/completed/1",
        "the run in KubeClaw: {:?}",
        run_row(&id, "started_by || '/' || status || '/' || tool_calls")
    );
    ensure!(
        run_row(&id, "principal::text")? == user_id,
        "the run belongs to the key's user"
    );
    ensure!(
        psql_scalar(&format!(
            "SELECT count(*) > 0 FROM authz_audit WHERE principal = '{user_id}' AND resource = 'tool:http_get' AND verdict = 'allow'"
        ))? == "t",
        "the tool call is audited under the key's user"
    );
    ensure!(
        !reply.contains("kcak_") && !reply.contains(&admin.addr),
        "OpenClaw's model was shown the key or the backend address"
    );

    // 3. KubeClaw decides what the task may use: without asking for approvals, a gated tool does not exist for the run.
    let reply = openclaw.ask(
        &openclaw_key,
        &ask_for_run(json!({"task": fetch(GATED, "oc-unoffered-2")})),
    )?;
    let run = run_view(&reply)?;
    ensure!(
        run["result"].as_str().is_some_and(|r| r.contains(&format!("unknown tool {GATED}")) && !r.contains("\"url\"")),
        "a gated tool is absent from the run: {run}"
    );

    // 4. With approvals the run parks. OpenClaw's turn is still waiting on its tool call when the owner (not OpenClaw) reads the
    //    request and approves it; the run resumes and OpenClaw's user gets the output.
    let pending_for = |marker: &str| -> Result<Value> {
        wait_until(
            "the parked run's approval request",
            BUDGET,
            Duration::from_millis(500),
            || {
                let (status, page) = owner_api(reqwest::Method::GET, "/v1/approvals", None)?;
                ensure!(status == 200, "GET /v1/approvals: HTTP {status} {page}");
                let Some(id) = page["items"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|a| a["id"].as_str())
                else {
                    return Ok(None);
                };
                let (_, item) =
                    owner_api(reqwest::Method::GET, &format!("/v1/approvals/{id}"), None)?;
                Ok(item["arguments"]
                    .to_string()
                    .contains(marker)
                    .then_some(item))
            },
            || "no pending approval".to_string(),
        )
    };
    let decide = |item: &Value, decision: &str| -> Result<()> {
        let (status, decided) = owner_api(
            reqwest::Method::POST,
            &format!(
                "/v1/approvals/{}/decision",
                item["id"].as_str().unwrap_or_default()
            ),
            Some(json!({"decision": decision, "arguments_sha256": item["arguments_sha256"]})),
        )?;
        ensure!(
            status == 200,
            "decision {decision}: HTTP {status} {decided}"
        );
        Ok(())
    };
    // The plain key OpenClaw holds cannot see or decide approvals.
    let refused = reqwest::blocking::Client::new()
        .get(format!("{}/v1/approvals", admin.addr))
        .bearer_auth(&openclaw_key)
        .timeout(Duration::from_secs(30))
        .send()?;
    ensure!(
        refused.status() == 403,
        "OpenClaw's key on /v1/approvals: HTTP {}",
        refused.status()
    );

    let prompt = ask_for_run(json!({"task": fetch(GATED, "oc-approved-3"), "approvals": true}));
    let approved = std::thread::scope(|scope| -> Result<String> {
        let turn = scope.spawn(|| openclaw.ask(&openclaw_key, &prompt));
        let item = pending_for("oc-approved-3")?;
        ensure!(
            !turn.is_finished(),
            "OpenClaw's turn waits while the run is parked"
        );
        ensure!(
            item["agent_run"]["id"].is_string(),
            "the request names its run: {item}"
        );
        decide(&item, "approve")?;
        turn.join()
            .map_err(|_| anyhow!("the OpenClaw turn panicked"))?
    })?;
    let run = run_view(&approved)?;
    ensure!(
        run["status"] == "completed"
            && run["result"]
                .as_str()
                .is_some_and(|r| r.contains("oc-approved-3")),
        "the approved run: {run}"
    );

    // 5. Denied by the owner: OpenClaw's user is told the run ended without the tool's output, and no Job ran for it.
    let jobs_before = job_names()?;
    let prompt = ask_for_run(json!({"task": fetch(GATED, "oc-denied-4"), "approvals": true}));
    let denied = std::thread::scope(|scope| -> Result<String> {
        let turn = scope.spawn(|| openclaw.ask(&openclaw_key, &prompt));
        let item = pending_for("oc-denied-4")?;
        decide(&item, "deny")?;
        turn.join()
            .map_err(|_| anyhow!("the OpenClaw turn panicked"))?
    })?;
    let run = run_view(&denied)?;
    ensure!(
        run["result"].as_str().is_some_and(
            |r| r.contains("The user declined this tool call.") && !r.contains("\"url\"")
        ),
        "the denied run as OpenClaw's model saw it: {run}"
    );
    ensure!(
        job_names()?.iter().all(|j| jobs_before.contains(j)),
        "a denied call created a Job"
    );

    // 6. The operator cuts the integration off by revoking its key: OpenClaw's next attempt is refused by KubeClaw and starts nothing.
    let runs_before = api_runs()?;
    let keys: Value =
        serde_json::from_str(&op(admin, &["api-key", "list", "--username", USER], None)?)?;
    let plain = keys
        .as_array()
        .or_else(|| keys["items"].as_array())
        .context("api-key list")?
        .iter()
        .find(|k| k["approvals"] != true)
        .and_then(|k| k["id"].as_str().map(str::to_string))
        .with_context(|| format!("OpenClaw's key is not listed: {keys}"))?;
    op(
        admin,
        &["api-key", "revoke", "--username", USER, "--id", &plain],
        None,
    )?;
    let cut_off = openclaw.turn(
        &openclaw_key,
        &ask_for_run(json!({"task": fetch("http_get", "oc-revoked-5")})),
    )?;
    let shown = cut_off["final"].as_str().unwrap_or_default();
    ensure!(
        shown.contains("KubeClaw refused POST /v1/agent-runs: HTTP 401")
            && !shown.contains("oc-revoked-5"),
        "OpenClaw's model is told KubeClaw refused the call: {cut_off}"
    );
    ensure!(api_runs()? == runs_before, "a revoked key started a run");

    // The operator's record of what OpenClaw did: four runs, all by API, with their spend under the integration's user.
    ensure!(
        runs_before == "4",
        "four API runs were started by OpenClaw: {runs_before}"
    );
    let (status, usage) = {
        let resp = reqwest::blocking::Client::new()
            .get(format!("{}/admin/usage?group_by=user", admin.addr))
            .bearer_auth(&admin.token)
            .timeout(Duration::from_secs(30))
            .send()?;
        (
            resp.status().as_u16(),
            resp.json::<Value>().unwrap_or(Value::Null),
        )
    };
    ensure!(
        status == 200
            && usage["rows"].as_array().is_some_and(|rows| rows
                .iter()
                .any(|r| r["key"] == USER && r["tokens"].as_i64() > Some(0))),
        "usage for the integration's user: HTTP {status} {usage}"
    );
    Ok(())
}
