// e2e/tests/agent_run_api.rs
//
// The external agent-run API (docs/specs/2026-12-02-v2-agent-run-api.md): `POST /v1/agent-runs`, `GET`, cancel and delete on the admin listener,
// driven through the real `kubeclaw-admin run ...` CLI with an API key and the fake LLM. Enabled by `KUBECLAW_AGENT_RUN_API=true` in
// e2e/manifests/kustomization.yaml.
//
// A start authorizes under the system channel `kubeclaw-api`, so the test performs BOTH operator steps of spec 8.1 through the admin CLI as the
// seeded admin: (1) a role carrying `invoke api:agent_runs`, `invoke agent:general` and the profile's tools bound to the channel instance
// (`binding create --subject-kind channel_instance`), and (2) the instance's `ceiling_role` set to that role (`channel-instance put`, which
// replaces the whole instance, so it is sent again with `"type": "api"`). The user then holds the same grants (the fixture) and gets an API key.
//
// fake-llm scripts a run by its task text (see subagents.rs): `CALL_TOOL:http_get:{"path":"/get?m=<marker>"}` fetches the marker, and
// `CALL_TOOL:slowfg:{"seconds":120}` keeps a run busy (`slowfg` is `tool-slow` registered as a FOREGROUND tool, the only slow tool a run can reach).
//
// Cleanup restores `kubeclaw-api` (its ceiling_role goes back, unless it is this fixture's own role left by a crashed run) and removes the role,
// the bindings, the API keys, the second user, every API run, and the tool manifests the fixture registered (a pre-existing one is left, with
// its timeout restored). It deletes ALL `source = 'agent'` task rows: acceptable ONLY on the dedicated e2e cluster (as subagents.rs).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) built from this branch (migration 0096) and `--test-threads=1`.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "arapi-user";
const OTHER: &str = "arapi-other";
const CHANNEL: &str = "arapi-http";
const ADMIN: &str = "arapi-admin";
const ADMIN_PW: &str = "arapi-admin-password-1";
const ROLE: &str = "arapi-runner";
const API_INSTANCE: &str = "kubeclaw-api";
const SLOW: &str = "slowfg";
/// The tool manifests the fixture registers.
const FIXTURE_TOOLS: [&str; 2] = ["http_get", SLOW];
const BUDGET: Duration = Duration::from_secs(240);

/// Armed before the first change: whatever step fails, the drop restores `kubeclaw-api` and removes what the test created.
struct Guard {
    admin: AdminSession,
    /// `GET /admin/channel-instances/kubeclaw-api` as it was before the test.
    original: Value,
    /// Which of the tools this fixture registers (`FIXTURE_TOOLS`) already existed before it ran: those are left alone, the others are removed.
    preexisting_tools: Vec<String>,
    /// `slowfg`'s `timeout_seconds` before the fixture changed it (`None`: the tool did not exist).
    slow_timeout: Option<String>,
    _serial: std::sync::MutexGuard<'static, ()>,
}

/// The body of a whole-instance PUT: the fields of the instance as read, with `ceiling_role` replaced (`None` removes it). `group_policy` and
/// `output` are left out so they return to their defaults, which is what the system channel is created with.
fn instance_body(original: &Value, ceiling_role: Option<&str>) -> Value {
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

impl Guard {
    fn cli(&self, args: &[&str]) -> Result<(bool, String, String)> {
        let mut full: Vec<&str> = args.to_vec();
        full.extend(["--token", &self.admin.token]);
        run_admin_cli(&self.admin.binary, &self.admin.addr, &full, None)
    }

    fn put_instance(&self, body: &Value) -> Result<()> {
        let file = std::env::temp_dir().join(format!("arapi-instance-{}.json", std::process::id()));
        std::fs::write(&file, body.to_string())?;
        let result = self.cli(&["channel-instance", "put", "--file", file.to_str().unwrap()]);
        let _ = std::fs::remove_file(&file);
        let (ok, _, err) = result?;
        ensure!(ok, "channel-instance put {API_INSTANCE}: {err}");
        Ok(())
    }

    fn sweep() {
        for sql in [
            "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:e2e-cleanup', cancel_reason = 'e2e' WHERE source = 'agent' AND status = 'running'".to_string(),
            "DELETE FROM task WHERE source = 'agent'".to_string(),
            format!("DELETE FROM conversation WHERE channel_instance_id IN ('{API_INSTANCE}', '{CHANNEL}')"),
            format!("DELETE FROM quota_bucket WHERE principal IN (SELECT id FROM \"user\" WHERE username IN ('{USER}', '{OTHER}'))"),
            format!("DELETE FROM admin_api_key WHERE user_id IN (SELECT id FROM \"user\" WHERE username IN ('{USER}', '{OTHER}'))"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("agent_run_api cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        // The bindings and the role first (the role is referenced by the instance until the PUT below), then the instance.
        // A `ceiling_role` of this fixture's own role (left by a crashed earlier run) is not a baseline: the instance goes back to none.
        let restore = instance_body(
            &self.original,
            self.original["ceiling_role"]
                .as_str()
                .filter(|r| *r != ROLE),
        );
        if let Err(e) = self.put_instance(&restore) {
            eprintln!("agent_run_api cleanup: restoring {API_INSTANCE} failed: {e:#}");
        }
        for (kind, subject) in [
            ("channel_instance", API_INSTANCE),
            ("user", USER),
            ("user", OTHER),
        ] {
            let _ = self.cli(&[
                "binding",
                "delete",
                "--role",
                ROLE,
                "--subject-kind",
                kind,
                "--subject",
                subject,
            ]);
        }
        let _ = self.cli(&["role", "delete", ROLE]);
        Guard::sweep();
        // The tool manifests: removed when the fixture created them, and `slowfg`'s timeout put back when it was there before.
        for tool in FIXTURE_TOOLS {
            if self.preexisting_tools.iter().any(|t| t == tool) {
                continue;
            }
            if let Err(e) = psql_scalar(&format!("DELETE FROM tool_manifest WHERE name = '{tool}'"))
            {
                eprintln!("agent_run_api cleanup: removing the tool {tool} failed: {e:#}");
            }
        }
        if let Some(timeout) = self.slow_timeout.as_deref().filter(|t| !t.is_empty()) {
            if let Err(e) = psql_scalar(&format!(
                "UPDATE tool_manifest SET timeout_seconds = {timeout} WHERE name = '{SLOW}'"
            )) {
                eprintln!("agent_run_api cleanup: restoring the timeout of {SLOW} failed: {e:#}");
            }
        }
        // The fixture user keeps nothing the other suites need; a failure here (a foreign key from an audit row) is harmless.
        if let Err(e) = psql_scalar(&format!(
            "DELETE FROM \"user\" WHERE username IN ('{USER}', '{OTHER}')"
        )) {
            eprintln!("agent_run_api cleanup: deleting the users failed: {e:#}");
        }
    }
}

struct Env {
    guard: Guard,
    /// API keys of the fixture user (holds the grants) and of a user without any.
    key: String,
    other_key: String,
}

fn env() -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    Guard::sweep();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let original = admin.json(&["channel-instance", "get", API_INSTANCE]).with_context(|| {
        format!("the system channel {API_INSTANCE} does not exist: the cluster must run this branch with KUBECLAW_AGENT_RUN_API=true (cluster-refresh.sh)")
    })?;
    ensure!(
        original["type"] == "api",
        "{API_INSTANCE} has type {}",
        original["type"]
    );
    // What the fixture will register or change, read BEFORE it does: the cleanup removes only what it created.
    let names = FIXTURE_TOOLS
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let preexisting_tools: Vec<String> = psql_scalar(&format!(
        "SELECT coalesce(string_agg(name, ','), '') FROM tool_manifest WHERE name IN ({names})"
    ))?
    .trim()
    .split(',')
    .filter(|t| !t.is_empty())
    .map(str::to_string)
    .collect();
    let slow_timeout = if preexisting_tools.iter().any(|t| t == SLOW) {
        Some(
            psql_scalar(&format!(
                "SELECT timeout_seconds::text FROM tool_manifest WHERE name = '{SLOW}'"
            ))?
            .trim()
            .to_string(),
        )
    } else {
        None
    };
    let guard = Guard {
        admin,
        original,
        preexisting_tools,
        slow_timeout,
        _serial: serial,
    };

    // The fixture: a user with the user grants. `--grant` names raw resources; `--grant-tool` adds `tool:<name>` and the tool's credential.
    let grants = ["api:agent_runs", "agent:general"];
    let slow_registration = format!("{SLOW}:tool-slow:e2e:");
    let extra = [
        "--register-tool",
        "http_get:tool-http-get:e2e:echo-passthrough",
        "--grant-tool",
        "http_get",
        "--register-tool",
        slow_registration.as_str(),
        "--grant-tool",
        SLOW,
    ];
    seed_e2e_fixture_with_capability_and(CHANNEL, USER, &grants, &[], &extra)?;
    // A manifest timeout above the 30 s default, so a long sleep is cut only by the cancel.
    psql_scalar(&format!(
        "UPDATE tool_manifest SET timeout_seconds = 300 WHERE name = '{SLOW}'"
    ))?;

    // Operator step 1: a role bound to the channel instance. Re-runnable: a binding or role left by a crashed run is reused.
    let role_file = std::env::temp_dir().join(format!("{ROLE}-{}.json", std::process::id()));
    std::fs::write(
        &role_file,
        json!({"permissions": [
            {"verb": "invoke", "resource": "api:agent_runs"},
            {"verb": "invoke", "resource": "agent:general"},
            {"verb": "invoke", "resource": "tool:http_get"},
            {"verb": "invoke", "resource": format!("tool:{SLOW}")},
            {"verb": "invoke", "resource": "credential:echo-passthrough"},
        ]})
        .to_string(),
    )?;
    let (ok, _, err) = guard.cli(&["role", "put", ROLE, "--file", role_file.to_str().unwrap()])?;
    let _ = std::fs::remove_file(&role_file);
    ensure!(ok, "role put {ROLE}: {err}");
    let (ok, _, err) = guard.cli(&[
        "binding",
        "create",
        "--role",
        ROLE,
        "--subject-kind",
        "channel_instance",
        "--subject",
        API_INSTANCE,
    ])?;
    ensure!(
        ok || err.contains("conflict"),
        "binding create {ROLE} -> {API_INSTANCE}: {err}"
    );

    // Operator step 2: the instance's ceiling_role (the unverified cap would otherwise remove everything). The whole instance is replaced.
    guard.put_instance(&instance_body(&guard.original, Some(ROLE)))?;
    let now = guard
        .admin
        .json(&["channel-instance", "get", API_INSTANCE])?;
    ensure!(
        now["ceiling_role"] == ROLE,
        "ceiling_role was not set: {now}"
    );
    ensure!(now["type"] == "api", "the type changed: {now}");

    // A second user with no grants at all.
    let (ok, _, err) = guard.cli(&["user", "create", "--username", OTHER])?;
    ensure!(ok || err.contains("conflict"), "user create {OTHER}: {err}");

    let mint = |username: &str| -> Result<String> {
        let name = unique("arapi");
        let (ok, key, err) =
            guard.cli(&["api-key", "create", "--username", username, "--name", &name])?;
        ensure!(
            ok && key.starts_with("kcak_"),
            "api-key create for {username}: {err}"
        );
        Ok(key)
    };
    let (key, other_key) = (mint(USER)?, mint(OTHER)?);
    Ok(Env {
        guard,
        key,
        other_key,
    })
}

fn parse(out: &str) -> Result<Value> {
    serde_json::from_str(out).with_context(|| format!("not JSON: {out}"))
}

fn fetch_task(marker: &str) -> String {
    format!("CALL_TOOL:http_get:{{\"path\":\"/get?m={marker}\"}}")
}

fn is_terminal(status: &str) -> bool {
    [
        "completed",
        "max_iterations",
        "context_exhausted",
        "timed_out",
        "cancelled",
        "failed",
    ]
    .contains(&status)
}

impl Env {
    /// `kubeclaw-admin run <args> --api-key <key>` against the admin listener.
    fn run(&self, key: &str, args: &[&str]) -> Result<(bool, String, String)> {
        let mut full = vec!["run"];
        full.extend_from_slice(args);
        full.extend(["--api-key", key]);
        run_admin_cli(
            &self.guard.admin.binary,
            &self.guard.admin.addr,
            &full,
            None,
        )
    }

    /// The view `run <args>` prints, with a success required.
    fn view(&self, args: &[&str]) -> Result<Value> {
        let (ok, out, err) = self.run(&self.key, args)?;
        ensure!(ok, "kubeclaw-admin run {args:?} failed: {err}");
        parse(&out)
    }

    fn get(&self, id: &str) -> Result<Value> {
        self.view(&["get", id])
    }

    /// Polls `run get` until `done` accepts the view.
    fn wait_view(&self, id: &str, what: &str, done: impl Fn(&str) -> bool) -> Result<Value> {
        let last = std::cell::RefCell::new(String::new());
        wait_until(
            what,
            BUDGET,
            Duration::from_millis(500),
            || {
                let v = self.get(id)?;
                *last.borrow_mut() = v.to_string();
                Ok(done(v["status"].as_str().unwrap_or("")).then_some(v))
            },
            || last.borrow().clone(),
        )
    }

    fn conversations_of(&self, id: &str) -> Result<String> {
        psql_scalar(&format!("SELECT count(*) FROM conversation WHERE channel_instance_id = '{API_INSTANCE}' AND conversation_ref = 'run:{id}'"))
    }
}

#[test]
fn a_run_started_with_an_api_key_completes_replays_by_key_and_is_deleted() -> Result<()> {
    let env = env()?;
    let marker = unique("arapi-marker");
    let key = unique("arapi-idem");

    // Start and wait for the end (the CLI waits up to 25 s; a slower run is waited for with `run wait`).
    let task = fetch_task(&marker);
    let started = env.view(&[
        "start",
        "--profile",
        "general",
        "--task",
        &task,
        "--idempotency-key",
        &key,
        "--wait",
        "25",
    ])?;
    let id = started["id"]
        .as_str()
        .ok_or_else(|| anyhow!("no id in {started}"))?
        .to_string();
    if !is_terminal(started["status"].as_str().unwrap_or("")) {
        let (ok, out, err) = env.run(&env.key, &["wait", &id, "--timeout", "200"])?;
        ensure!(ok, "run wait {id}: {out} {err}");
    }

    // `run get`: completed, with the text of the report containing the fetched marker.
    let got = env.get(&id)?;
    ensure!(got["status"] == "completed", "{got}");
    ensure!(
        got["profile"] == "general" && got["is_error"] == false,
        "{got}"
    );
    let result = got["result"]
        .as_str()
        .ok_or_else(|| anyhow!("no result: {got}"))?;
    ensure!(
        result.contains(&marker),
        "the result lacks the marker {marker}: {result}"
    );
    ensure!(got["result_source"] == "task", "{got}");
    ensure!(got["task"] == task.as_str(), "{got}");

    // An idempotent retry (same key, same profile) is the same run, and no second conversation exists.
    let again = env.view(&[
        "start",
        "--profile",
        "general",
        "--task",
        &task,
        "--idempotency-key",
        &key,
    ])?;
    ensure!(
        again["id"] == id.as_str(),
        "the retry started another run: {again}"
    );
    ensure!(
        env.conversations_of(&id)? == "1",
        "expected exactly one conversation for run {id}"
    );

    // The list shows it (and only the caller's own runs).
    let page = env.view(&["list", "--status", "completed", "--profile", "general"])?;
    ensure!(
        // The CLI follows every page and prints the merged items.
        page.as_array()
            .is_some_and(|items| items.iter().any(|i| i["id"] == id.as_str())),
        "{page}"
    );
    let (ok, out, _) = env.run(&env.other_key, &["list"])?;
    ensure!(
        ok && parse(&out)?.as_array().is_some_and(Vec::is_empty),
        "another user's list is not empty: {out}"
    );
    let (ok, _, err) = env.run(&env.other_key, &["get", &id])?;
    ensure!(
        !ok && err.contains("not found"),
        "another user's get of {id}: ok={ok} {err}"
    );

    // Delete a terminal run: gone, and its key is burned.
    let deleted = env.view(&["delete", &id])?;
    ensure!(deleted["exists"] == false, "{deleted}");
    let (ok, _, err) = env.run(&env.key, &["get", &id])?;
    ensure!(
        !ok && err.contains("not found"),
        "get after delete: ok={ok} {err}"
    );
    ensure!(
        env.conversations_of(&id)? == "0",
        "the conversation of {id} was not deleted"
    );
    let (ok, _, err) = env.run(
        &env.key,
        &[
            "start",
            "--profile",
            "general",
            "--task",
            &task,
            "--idempotency-key",
            &key,
        ],
    )?;
    ensure!(
        !ok && err.contains("idempotency_key_used"),
        "the key of a deleted run: ok={ok} {err}"
    );
    Ok(())
}

#[test]
fn a_slow_run_is_cancelled_and_then_deleted() -> Result<()> {
    let env = env()?;
    let task = format!("CALL_TOOL:{SLOW}:{{\"seconds\":120}}");
    let started = env.view(&["start", "--profile", "general", "--task", &task])?;
    let id = started["id"]
        .as_str()
        .ok_or_else(|| anyhow!("no id in {started}"))?
        .to_string();
    ensure!(
        started["status"] == "pending" || started["status"] == "running",
        "{started}"
    );

    // Delete refuses a run that has not ended.
    env.wait_view(&id, "the run to start", |s| s == "running")?;
    let (ok, _, err) = env.run(&env.key, &["delete", &id])?;
    ensure!(
        !ok && err.contains("run_not_terminal"),
        "delete of a running run: ok={ok} {err}"
    );

    let cancelled = env.view(&["cancel", &id])?;
    ensure!(cancelled["id"] == id.as_str(), "{cancelled}");
    let end = env.wait_view(&id, "the run to end cancelled", is_terminal)?;
    ensure!(
        end["status"] == "cancelled" && end["is_error"] == true,
        "{end}"
    );
    // `run wait` exits 1 for any end but `completed`, and still prints the final view.
    let (ok, out, _) = env.run(&env.key, &["wait", &id, "--timeout", "30"])?;
    ensure!(
        !ok && parse(&out)?["status"] == "cancelled",
        "run wait of a cancelled run: ok={ok} {out}"
    );
    // A repeated cancel of an ended run is not an error.
    ensure!(
        env.view(&["cancel", &id])?["status"] == "cancelled",
        "repeated cancel"
    );

    ensure!(
        env.view(&["delete", &id])?["exists"] == false,
        "delete of the cancelled run"
    );
    let (ok, _, err) = env.run(&env.key, &["get", &id])?;
    ensure!(
        !ok && err.contains("not found"),
        "get after delete: ok={ok} {err}"
    );
    Ok(())
}

#[test]
fn a_user_without_the_grant_is_refused_with_403() -> Result<()> {
    let env = env()?;
    let task = fetch_task(&unique("arapi-denied"));
    let (ok, out, err) = env.run(
        &env.other_key,
        &["start", "--profile", "general", "--task", &task],
    )?;
    ensure!(
        !ok,
        "a user without `invoke api:agent_runs` started a run: {out}"
    );
    ensure!(err.contains("not authorized"), "{err}");
    ensure!(
        err.contains("this account may not start agent runs through the API")
            && err.contains("api_not_permitted"),
        "{err}"
    );
    // Nothing was created for it: no run, no conversation.
    let rows = psql_scalar(&format!(
        "SELECT count(*) FROM agent_run r JOIN \"user\" u ON u.id = r.principal WHERE u.username = '{OTHER}'"
    ))?;
    ensure!(rows == "0", "{rows} run rows exist for the refused user");
    Ok(())
}
