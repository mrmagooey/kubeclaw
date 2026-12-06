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
// Two tests:
//
//   openclaw_keeps_its_loop_...     OpenClaw on this host. It proves the integration: runs, grants, approvals, revocation. Here
//                                   OpenClaw is only ASKED to stay inside KubeClaw (a few of its local tools are denied in its own
//                                   config); nothing stops the process from reaching anything else.
//   a_confined_openclaw_pod_...     OpenClaw in a pod that CANNOT reach anything else: NetworkPolicies admit the coordinator's API
//                                   listener and its own model pod only (which alone may reach the broker), with no DNS, no service
//                                   account token, a read-only root filesystem and no privileges. Probes from inside the pod, a control
//                                   pod without the policy, and OpenClaw's own `exec` tool switched on for one turn prove it.
//
// BOTH ARE IGNORED BY DEFAULT: they need OpenClaw from the npm registry (about 660 MB installed), which the gate's hosts do not
// have. The second also needs the OpenClaw image in the cluster.
//
//   cd e2e/openclaw && npm ci && ./build-image.sh <profile>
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
        // The shim prints a line per request; keep reading its stdout, or its next write would fail on a closed pipe.
        let mut lines = std::io::BufReader::new(shim.stdout.take().context("shim stdout")?);
        let mut ready = String::new();
        std::io::BufRead::read_line(&mut lines, &mut ready)?;
        std::thread::spawn(move || std::io::copy(&mut lines, &mut std::io::sink()));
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

/// The KubeClaw side both tests start from: the integration's user and grants, the API channel's ceiling role, OpenClaw's plain
/// key and the owner's approvals key.
struct Prepared {
    backend: Backend,
    openclaw_key: String,
    owner_key: String,
}

fn prepare() -> Result<Prepared> {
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
        let mut args = vec!["api-key", "create", "--name", name.as_str()];
        // An approvals key is its own user's act (`/v1/api-keys`, no `--username`); the operator mints any other for the user.
        if !extra.contains(&"--approvals") {
            args.extend(["--username", USER]);
        }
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
    Ok(Prepared {
        backend,
        openclaw_key,
        owner_key,
    })
}

#[test]
#[ignore = "needs OpenClaw from npm: `cd e2e/openclaw && npm ci`, then run with --ignored"]
fn openclaw_keeps_its_loop_and_runs_governed_tools_through_the_agent_run_api() -> Result<()> {
    let Prepared {
        backend,
        openclaw_key,
        owner_key,
    } = prepare()?;
    let admin = &backend.admin;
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

// ---------- OpenClaw confined in a pod ----------

const POD: &str = "openclaw-client";
const MODEL_POD: &str = "openclaw-model";
const CONTROL_POD: &str = "openclaw-control";
const IMAGE: &str = "kubeclaw-e2e-openclaw:e2e";
const OPENCLAW_MJS: &str = "/opt/openclaw/node_modules/openclaw/openclaw.mjs";
const POD_CONFIG: &str = "/home/openclaw/openclaw.json";
const POD_OPEN_CONFIG: &str = "/home/openclaw/openclaw-open.json";
const POD_PROBE: &str = "/home/openclaw/probe.js";

/// `node probe.js name=host:port ...` prints `name=open`, `name=timeout` (4 s; what a dropped packet looks like) or the socket
/// error code (`ECONNREFUSED`: the address answered, nothing listens).
const PROBE_JS: &str = r#"const net = require("net");
(async () => {
  for (const arg of process.argv.filter((a) => /^\w+=[^=]+:\d+$/.test(a))) {
    const [name, target] = arg.split("=");
    const [host, port] = target.split(":");
    await new Promise((resolve) => {
      const s = net.connect({ host, port: Number(port) });
      const done = (v) => { console.log(`${name}=${v}`); s.destroy(); resolve(); };
      s.setTimeout(4000, () => done("timeout"));
      s.on("connect", () => done("open"));
      s.on("error", (e) => done(e.code));
    });
  }
})();
"#;

/// Every tool this OpenClaw version offers its model besides the plugin's two (with tool search off). All denied in the confined
/// configuration; the test then checks the list OpenClaw really sends, so a tool a later OpenClaw adds is caught there.
const OPENCLAW_BUILT_IN_TOOLS: &[&str] = &[
    "agents_wait",
    "apply_patch",
    "ask_user",
    "automations",
    "conversations_list",
    "conversations_send",
    "conversations_turn",
    "create_goal",
    "dashboard",
    "edit",
    "exec",
    "gateway",
    "get_goal",
    "github_read",
    "github_search",
    "intent",
    "ls",
    "memory_get",
    "memory_search",
    "plugins",
    "portal",
    "presence",
    "process",
    "progress_card",
    "read",
    "secrets",
    "session_project",
    "session_status",
    "sessions",
    "sessions_create",
    "sessions_history",
    "sessions_list",
    "sessions_search",
    "sessions_send",
    "sessions_spawn",
    "sessions_yield",
    "skill_workshop",
    "skills_read",
    "skills_search",
    "subagents",
    "terminal",
    "theme",
    "update_goal",
    "web_fetch",
    "write",
];

fn cluster_ip(namespace: &str, service: &str) -> Result<String> {
    let ip = kubectl(&[
        "-n",
        namespace,
        "get",
        "svc",
        service,
        "-o",
        "jsonpath={.spec.clusterIP}",
    ])?;
    ensure!(
        !ip.trim().is_empty(),
        "service {namespace}/{service} has no ClusterIP"
    );
    Ok(ip.trim().to_string())
}

/// `kubectl exec <pod> -c <container> -- <args>` with optional stdin: `(succeeded, stdout, stderr)`.
fn pod_exec(
    pod: &str,
    container: &str,
    args: &[&str],
    stdin: Option<&str>,
) -> Result<(bool, String, String)> {
    use std::io::Write;
    let mut cmd = kubectl_cmd();
    cmd.args(["exec", "-n", NAMESPACE]);
    if stdin.is_some() {
        cmd.arg("-i");
    }
    cmd.args([pod, "-c", container, "--"]).args(args);
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("kubectl exec")?;
    if let Some(input) = stdin {
        child
            .stdin
            .take()
            .context("kubectl exec stdin")?
            .write_all(input.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

/// Writes a file inside the pod's OpenClaw container.
fn pod_write(pod: &str, path: &str, content: &str) -> Result<()> {
    let (ok, _, err) = pod_exec(
        pod,
        "openclaw",
        &["sh", "-c", &format!("cat > {path}")],
        Some(content),
    )?;
    ensure!(ok, "writing {path} in {pod}: {err}");
    Ok(())
}

/// TCP probes from inside a pod: `name -> open | timeout | <error code>`.
fn probe(
    pod: &str,
    targets: &[(&str, String)],
) -> Result<std::collections::BTreeMap<String, String>> {
    let args: Vec<String> = targets.iter().map(|(n, t)| format!("{n}={t}")).collect();
    let mut argv: Vec<&str> = vec!["node", "-e", PROBE_JS, "--"];
    argv.extend(args.iter().map(String::as_str));
    // `kubectl run` names the control pod's only container after the pod.
    let container = if pod == CONTROL_POD {
        CONTROL_POD
    } else {
        "openclaw"
    };
    let (ok, out, err) = pod_exec(pod, container, &argv, None)?;
    ensure!(ok, "the probe in {pod} failed: {err}");
    Ok(out
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect())
}

/// One `openclaw agent exec` turn inside the confined pod, against `config`: the JSON envelope.
fn pod_turn(config: &str, prompt: &str) -> Result<Value> {
    let (_, stdout, stderr) = pod_exec(
        POD,
        "openclaw",
        &[
            "node",
            OPENCLAW_MJS,
            "agent",
            "exec",
            prompt,
            "--json",
            "--timeout",
            "240",
            "--config",
            config,
            "--cwd",
            "/home/openclaw/workspace",
        ],
        None,
    )?;
    let start = stdout
        .find('{')
        .with_context(|| format!("openclaw printed no JSON: {stdout} {stderr}"))?;
    serde_json::Deserializer::from_str(&stdout[start..])
        .into_iter::<Value>()
        .next()
        .context("empty JSON")?
        .with_context(|| format!("openclaw's envelope is not JSON: {stdout}"))
}

/// The tool names OpenClaw offered its model on its most recent request (the sidecar prints them).
fn offered_tools() -> Result<Vec<String>> {
    let logs = kubectl(&["-n", NAMESPACE, "logs", MODEL_POD, "-c", "model"])?;
    let last = logs
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("SHIM_TOOLS "))
        .context("the model sidecar logged no request")?;
    Ok(serde_json::from_str(last)?)
}

struct Pods;

impl Pods {
    fn remove() {
        for args in [
            vec![
                "delete",
                "pod",
                POD,
                MODEL_POD,
                CONTROL_POD,
                "--ignore-not-found",
                "--wait=true",
                "--timeout=60s",
            ],
            vec![
                "delete",
                "networkpolicy",
                POD,
                MODEL_POD,
                "--ignore-not-found",
            ],
            vec!["delete", "service", MODEL_POD, "--ignore-not-found"],
            vec!["delete", "secret", POD, MODEL_POD, "--ignore-not-found"],
        ] {
            let mut full = vec!["-n", NAMESPACE];
            full.extend(args);
            if let Err(e) = kubectl(&full) {
                eprintln!("openclaw_client cleanup failed: {e:#}");
            }
        }
    }
}

impl Drop for Pods {
    fn drop(&mut self) {
        Pods::remove();
    }
}

// The first test trusts OpenClaw's own configuration. This one does not: OpenClaw runs in a pod whose NetworkPolicy admits two
// destinations, the coordinator's API listener and the broker, and nothing else, with no DNS, no service account token, a
// read-only root filesystem and no privileges. Its model is reached through the broker (the sidecar holds a token for the one
// catalog entry `chat`); its only governed way to act is the agent-run API.
//
// What makes the denials mean something: a control pod of the same image with no policy reaches every one of the probed targets,
// and inside the confined pod OpenClaw's own `exec` tool is switched ON for one turn, so the requests that fail are made by an
// OpenClaw tool that really ran.
#[test]
#[ignore = "needs the OpenClaw image in the cluster: `e2e/openclaw/build-image.sh <profile>`, then run with --ignored"]
fn a_confined_openclaw_pod_reaches_kubeclaw_and_nothing_else() -> Result<()> {
    let Prepared {
        backend,
        openclaw_key,
        owner_key: _,
    } = prepare()?;
    let admin = &backend.admin;
    let user_id = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{USER}'"
    ))?;
    Pods::remove();
    let _pods = Pods;

    // ---- the pods ----
    let coordinator = cluster_ip(NAMESPACE, "coordinator")?;
    let broker = cluster_ip(NAMESPACE, "broker")?;
    let model_token = mint(shared_ring(), "openclaw-model", &user_id, &["chat"], 3600)?;
    create_binary_secret_multi(POD, &[("api-key", openclaw_key.as_bytes())])?;
    create_binary_secret_multi(MODEL_POD, &[("model-token", model_token.as_bytes())])?;
    let manifest = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("openclaw/k8s/openclaw-client.yaml"),
    )?
    .replace("__NAMESPACE__", NAMESPACE)
    .replace("__COORDINATOR_IP__", &coordinator)
    .replace("__BROKER_IP__", &broker);
    kubectl_apply(&manifest)?;
    kubectl(&[
        "-n",
        NAMESPACE,
        "run",
        CONTROL_POD,
        "--image",
        IMAGE,
        "--image-pull-policy=Never",
        "--restart=Never",
        "--command",
        "--",
        "sleep",
        "infinity",
    ])?;
    for pod in [POD, MODEL_POD, CONTROL_POD] {
        kubectl(&["-n", NAMESPACE, "wait", "--for=condition=Ready", &format!("pod/{pod}"), "--timeout=120s"]).with_context(|| {
            format!("PRECONDITION: pod {pod} is not Ready; is the image loaded? run `e2e/openclaw/build-image.sh <profile>`")
        })?;
    }
    let model = cluster_ip(NAMESPACE, MODEL_POD)?;

    // ---- 1. the network, probed from inside ----
    // A listener on this host stands for "anywhere outside the cluster": pods reach the host through the node's gateway address.
    let outside = std::net::TcpListener::bind("0.0.0.0:0")?;
    outside.set_nonblocking(true)?;
    let node_ip = kubectl(&[
        "get",
        "nodes",
        "-o",
        "jsonpath={.items[0].status.addresses[?(@.type==\"InternalIP\")].address}",
    ])?;
    let gateway = format!(
        "{}.1",
        node_ip
            .trim()
            .rsplit_once('.')
            .context("node InternalIP")?
            .0
    );
    let accepted = || std::iter::from_fn(|| outside.accept().ok()).count();
    let upstream = format!("{}:8080", cluster_ip(NAMESPACE, "echo-upstream")?);
    let dns = format!("{}:53", cluster_ip("kube-system", "kube-dns")?);
    let outside_addr = format!("{gateway}:{}", outside.local_addr()?.port());
    // (The coordinator's channel and blob listeners and Dex are not probed: their own ingress policies already close them to
    // every unlabelled pod, the control included, so they would say nothing about these policies.)
    let denied_targets = [
        ("broker", format!("{broker}:8443")),
        (
            "model_provider_directly",
            format!("{}:8080", cluster_ip(NAMESPACE, "fake-llm")?),
        ),
        ("tool_upstream_directly", upstream.clone()),
        ("cluster_dns", dns.clone()),
        (
            "kubernetes_api",
            format!("{}:443", cluster_ip("default", "kubernetes")?),
        ),
        ("outside_the_cluster", outside_addr.clone()),
    ];
    let allowed_targets = [
        ("kubeclaw_api", format!("{coordinator}:9002")),
        ("its_model", format!("{model}:18080")),
    ];

    // Control: without the policy, every target the confined pod must not reach is reachable.
    let control = probe(CONTROL_POD, &denied_targets)?;
    for (name, _) in &denied_targets {
        ensure!(
            control.get(*name).map(String::as_str) == Some("open"),
            "CONTROL: an unconfined pod cannot reach {name} either: {control:?}"
        );
    }
    ensure!(
        accepted() >= 1,
        "CONTROL: the host listener saw no connection from the unconfined pod"
    );
    // Why the broker is on the denied list: it serves its uncredentialed catalog entries to any pod that reaches it, with no
    // token. The control pod gets the tool upstream that way.
    let (ok, through_broker, err) = pod_exec(
        CONTROL_POD,
        CONTROL_POD,
        &[
            "node",
            "-e",
            &format!(
                "fetch('http://{broker}:8443/echo-passthrough/get').then(r=>console.log(r.status))"
            ),
        ],
        None,
    )?;
    ensure!(
        ok && through_broker.trim() == "200",
        "CONTROL: a passthrough entry through the broker without a token: {through_broker} {err}"
    );

    let confined = probe(POD, &[&denied_targets[..], &allowed_targets[..]].concat())?;
    for (name, _) in &denied_targets {
        ensure!(
            confined.get(*name).map(String::as_str) == Some("timeout"),
            "the confined pod reached {name}: {confined:?}"
        );
    }
    for (name, _) in &allowed_targets {
        ensure!(
            confined.get(*name).map(String::as_str) == Some("open"),
            "the confined pod cannot reach {name}: {confined:?}"
        );
    }
    ensure!(
        accepted() == 0,
        "a connection from the confined pod arrived outside the cluster"
    );
    // The model pod answers OpenClaw only.
    let inbound = probe(
        CONTROL_POD,
        &[("into_the_model_pod", format!("{model}:18080"))],
    )?;
    ensure!(
        inbound["into_the_model_pod"] == "timeout",
        "another pod reached OpenClaw's model pod: {inbound:?}"
    );
    // The model pod's broker token is for the one catalog entry: a credentialed entry it does not name is refused.
    let (ok, other_entry, err) = pod_exec(
        MODEL_POD,
        "model",
        &[
            "node",
            "-e",
            &format!(
                "const t=require('fs').readFileSync('/var/run/model/model-token','utf8').trim();\
                 fetch('http://{broker}:8443/echo-credentialed/get',{{headers:{{'x-kubeclaw-token':t}}}}).then(r=>console.log(r.status))"
            ),
        ],
        None,
    )?;
    ensure!(
        ok && other_entry.trim() == "403",
        "the model token on another credentialed entry: {other_entry} {err}"
    );

    // ---- 2. OpenClaw in the pod ----
    let mut deny: Vec<&str> = OPENCLAW_BUILT_IN_TOOLS.to_vec();
    let config = |deny: &[&str]| {
        json!({
            "agents": {"defaults": {"model": {"primary": "scripted/fake-chat-1"}}},
            "models": {"providers": {"scripted": {
                "baseUrl": format!("http://{model}:18080/v1"),
                "api": "openai-completions",
                "auth": "none",
                "models": [{"id": "fake-chat-1", "name": "scripted"}],
            }}},
            "tools": {"toolSearch": false, "alsoAllow": ["kubeclaw_run", "kubeclaw_run_status"], "deny": deny},
        })
    };
    let (ok, _, err) = pod_exec(
        POD,
        "openclaw",
        &[
            "mkdir",
            "-m",
            "700",
            "/home/openclaw",
            "/home/openclaw/workspace",
        ],
        None,
    )?;
    ensure!(ok, "creating OpenClaw's home in the pod: {err}");
    pod_write(POD, POD_PROBE, PROBE_JS)?;
    pod_write(POD, POD_CONFIG, &config(&deny).to_string())?;
    let (ok, out, err) = pod_exec(
        POD,
        "openclaw",
        &[
            "node",
            OPENCLAW_MJS,
            "plugins",
            "install",
            "--link",
            "--force",
            "--accept-capabilities",
            "/opt/openclaw/plugin",
        ],
        None,
    )?;
    ensure!(ok, "openclaw plugins install in the pod: {out}{err}");
    // The same configuration with OpenClaw's own `exec` allowed, for step 4. (The install wrote the plugin into the first file.)
    let (_, installed, _) = pod_exec(POD, "openclaw", &["cat", POD_CONFIG], None)?;
    let mut open: Value = serde_json::from_str(&installed)
        .context("the pod's OpenClaw config after the plugin install")?;
    deny.retain(|t| *t != "exec");
    open["tools"]["deny"] = json!(deny);
    pod_write(POD, POD_OPEN_CONFIG, &open.to_string())?;

    // 3. Governed execution from the confined pod: OpenClaw's model (through the broker) calls `kubeclaw_run`; the tool reaches the
    //    upstream the pod itself cannot reach, as a KubeClaw Job.
    let envelope = pod_turn(
        POD_CONFIG,
        &ask_for_run(json!({"task": fetch("http_get", "oc-pod-1")})),
    )?;
    ensure!(
        envelope["ok"] == true,
        "the confined OpenClaw turn failed: {envelope}"
    );
    let run = run_view(envelope["final"].as_str().unwrap_or_default())?;
    ensure!(
        run["status"] == "completed"
            && run["result"]
                .as_str()
                .is_some_and(|r| r.contains("oc-pod-1")),
        "the run started from the confined pod: {run}"
    );
    ensure!(
        run_row(
            run["id"].as_str().unwrap_or_default(),
            "started_by || '/' || principal::text"
        )? == format!("api/{user_id}"),
        "the run belongs to the key's user"
    );
    // The model was offered the two KubeClaw tools and nothing else.
    let offered = offered_tools()?;
    ensure!(
        offered == ["kubeclaw_run", "kubeclaw_run_status"],
        "OpenClaw offered its model other tools: {offered:?}"
    );

    // 4. Defence in depth: with OpenClaw's own `exec` tool allowed, the tool runs (it reaches the KubeClaw API and prints so), and
    //    its requests anywhere else fail, as does a write outside its scratch directories.
    let command = format!(
        "node {POD_PROBE} api={coordinator}:9002 broker={broker}:8443 upstream={upstream} outside={outside_addr} dns={dns}; \
         touch /opt/openclaw/x 2>&1 || echo WRITE_REFUSED"
    );
    let envelope = pod_turn(
        POD_OPEN_CONFIG,
        &format!("CALL_TOOL:exec:{}", json!({"command": command})),
    )?;
    let shown = envelope["final"].as_str().unwrap_or_default();
    ensure!(
        offered_tools()?.contains(&"exec".to_string()),
        "exec was not offered in the open configuration"
    );
    ensure!(
        shown.contains("api=open"),
        "OpenClaw's exec tool did not run (no positive control): {envelope}"
    );
    for blocked in [
        "broker=timeout",
        "upstream=timeout",
        "outside=timeout",
        "dns=timeout",
        "WRITE_REFUSED",
    ] {
        ensure!(
            shown.contains(blocked),
            "OpenClaw's own exec tool got past the confinement ({blocked} missing): {shown}"
        );
    }
    ensure!(
        accepted() == 0,
        "OpenClaw's exec tool reached outside the cluster"
    );
    let _ = admin;
    Ok(())
}
