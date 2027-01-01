// e2e/tests/tool_call_api.rs
//
// Direct tool calls (docs/specs/2026-12-05-v2-tool-call-api.md) on the real cluster, through the real `kubeclaw-admin tool-call ...`
// CLI with API keys: `POST /v1/tool-calls` runs ONE registry tool as a real Job with no model request, under the caller's grants,
// the API channel's ceiling, the approval gate and the key's own tool scope.
//
// What only a cluster can show: the tool is a real `tool-http-get` Job behind the broker, fake-llm receives NO request for a call
// (every count is a before/after delta of its /debug/calls), a parked call is decided on `/v1/approvals` by the owner's approvals
// key and then runs, and a tool-call key is refused everywhere else on the listener.
//
// As agent_run_api.rs: the system channel `kubeclaw-api` gets a ceiling role for the test and is put back afterwards. The gated tool
// is `tool-http-get` under a name only this file uses, flagged `requires_approval` by a direct UPDATE (the admin API refuses the
// fixture's `:e2e` image) and reset by the guard.
//
// `a_task_bound_call_runs_in_the_tasks_scope_for_its_subject` (docs/specs/2027-01-01-v2-task-bound-tool-calls.md): the key's user, an
// integration user holding `invoke task_call:echo`, binds calls to a running `echo` capability task of another user whose target scope
// names the echo upstream only. `scope_get` (entry `echo-credentialed`, the upstream) is answered; `scope_get_other` (entry `scope-other`)
// is refused by the broker as `out_of_scope` bound and answered unbound; the run records the task's user as its subject; a capability the
// key's user holds no grant for is `403 task_not_permitted`, an unknown or cancelled task `404`; erasing the task's user erases the bound
// calls. The scope tools need the catalog patch entries `echo-credentialed` and `scope-other` (as in task_target_scope.rs). The
// per-task NetworkPolicy of a bound `network: profile` pod is not exercised here: it needs the gate overlay and Cilium, and the bound
// call reuses the scope claim path task_target_scope.rs proves.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) built from this branch (migrations 0100 and 0135,
// `KUBECLAW_AGENT_RUN_API=true` in the e2e overlay) and `--test-threads=1`.
mod support;

use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

const ADMIN: &str = "toolcall-admin";
const ADMIN_PW: &str = "toolcall-admin-password-1";
const USER: &str = "toolcall-user";
const USER_PW: &str = "toolcall-user-password-1";
const SEED_INSTANCE: &str = "toolcall-seed";
const API_INSTANCE: &str = "kubeclaw-api";
const ROLE: &str = "toolcall-api-caller";
const GATED: &str = "toolcall_gated";
const UNGRANTED: &str = "toolcall_ungranted";
const BUDGET: Duration = Duration::from_secs(120);
/// The task-bound case: the external ids of its fixture tasks, the two scope tools and the upstream the scope names.
const BOUND_PREFIX: &str = "tcb-";
const IN_SCOPE_TOOL: &str = "scope_get";
const OTHER_TOOL: &str = "scope_get_other";
const UPSTREAM_HOST: &str = "echo-upstream.kubeclaw-e2e.svc.cluster.local";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const OUT_OF_SCOPE_NOTE: &str = "destination outside the task's target scope";

fn op(admin: &AdminSession, args: &[&str], stdin: Option<&str>) -> Result<String> {
    let mut full = args.to_vec();
    full.extend(["--token", &admin.token]);
    let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &full, stdin)?;
    ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
    Ok(out)
}

fn op_file(admin: &AdminSession, args: &[&str], body: &Value) -> Result<String> {
    let path = std::env::temp_dir().join(format!("{}.json", unique("toolcall-e2e")));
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
        format!("UPDATE \"user\" SET integration = false WHERE username = '{USER}'"),
        format!(
            "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:e2e', cancel_reason = 'cancelled' \
             WHERE source = 'capability' AND capability = 'echo' AND external_id LIKE '{BOUND_PREFIX}%' AND status = 'running'"
        ),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("tool_call_api cleanup failed ({sql}): {e:#}");
        }
    }
}

/// Puts `kubeclaw-api` back as it was and removes the test's role and rows.
struct Guard {
    admin: AdminSession,
    original: Value,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let restore = api_instance_body(
            &self.original,
            self.original["ceiling_role"]
                .as_str()
                .filter(|r| *r != ROLE),
        );
        if let Err(e) = op_file(&self.admin, &["channel-instance", "put"], &restore) {
            eprintln!("tool_call_api cleanup: restoring {API_INSTANCE} failed: {e:#}");
        }
        let _ = op(&self.admin, &["role", "delete", ROLE], None);
        sweep();
    }
}

fn get_args(marker: &str) -> String {
    json!({"path": format!("/get?m={marker}")}).to_string()
}

#[test]
fn a_program_with_a_scoped_key_runs_single_tool_calls_under_kubeclaws_rules() -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    sweep();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let original: Value = serde_json::from_str(&op(&admin, &["channel-instance", "get", API_INSTANCE], None).with_context(|| {
        format!("the system channel {API_INSTANCE} does not exist: the cluster needs KUBECLAW_AGENT_RUN_API=true (cluster-refresh.sh)")
    })?)?;
    let guard = Guard { admin, original };
    let admin = &guard.admin;

    // ---- the user, what it may call, and what the API channel allows ----
    // `UNGRANTED` is registered and granted to nobody; `api:tool_calls` is the permission of this API (not `api:agent_runs`).
    let gated = format!("{GATED}:tool-http-get:e2e:echo-passthrough");
    let ungranted = format!("{UNGRANTED}:tool-http-get:e2e:echo-passthrough");
    seed_e2e_fixture_with_capability_and(
        SEED_INSTANCE,
        USER,
        &["api:tool_calls"],
        &[],
        &[
            "--register-tool",
            "http_get:tool-http-get:e2e:echo-passthrough",
            "--grant-tool",
            "http_get",
            "--register-tool",
            &gated,
            "--grant-tool",
            GATED,
            "--register-tool",
            &ungranted,
        ],
    )?;
    psql_scalar(&format!(
        "UPDATE tool_manifest SET requires_approval = true WHERE name = '{GATED}'"
    ))?;
    op_file(
        admin,
        &["role", "put", ROLE],
        &json!({"permissions": [
            {"verb": "invoke", "resource": "api:tool_calls"},
            {"verb": "invoke", "resource": "tool:http_get"},
            {"verb": "invoke", "resource": format!("tool:{GATED}")},
            {"verb": "invoke", "resource": format!("tool:{UNGRANTED}")},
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
        &api_instance_body(&guard.original, Some(ROLE)),
    )?;

    // ---- keys ----
    // The program gets a tool-call key for `http_get` only. A second key names the gated tool too. The owner keeps an approvals key
    // (only the user can mint one), so the program cannot approve its own calls.
    // `own`: the user mints with their own session (`/v1/api-keys`); otherwise an operator names the user (`/admin/users/<u>/api-keys`).
    let mint = |extra: &[&str], token: &str, own: bool| -> Result<String> {
        let name = unique("toolcall-key");
        let mut args = vec!["api-key", "create", "--name", name.as_str()];
        if !own {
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
    let narrow_key = mint(&["--tool", "http_get"], &admin.token, false)?;
    let wide_key = mint(
        &["--tool", "http_get", "--tool", GATED, "--tool", UNGRANTED],
        &admin.token,
        false,
    )?;
    op(
        admin,
        &["user", "set-password", "--username", USER],
        Some(&format!("{USER_PW}\n")),
    )?;
    let owner_token = admin_login_waiting_out_throttle(&admin.binary, &admin.addr, USER, USER_PW)?;
    let owner_key = mint(&["--approvals"], &owner_token, true)?;

    // `kubeclaw-admin <args> --api-key <key>`: `(succeeded, stdout, stderr)`.
    let cli = |key: &str, args: &[&str]| -> Result<(bool, String, String)> {
        let mut full = args.to_vec();
        full.extend(["--api-key", key]);
        run_admin_cli(&admin.binary, &admin.addr, &full, None)
    };
    let view = |key: &str, args: &[&str]| -> Result<Value> {
        let (ok, out, err) = cli(key, args)?;
        ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
        serde_json::from_str(&out).with_context(|| format!("not JSON: {out}"))
    };
    let wait_status = |key: &str, id: &str, want: &[&str]| -> Result<Value> {
        let last = std::cell::RefCell::new(String::new());
        wait_until(
            &format!("tool call {id} to be {want:?}"),
            BUDGET,
            Duration::from_millis(500),
            || {
                let v = view(key, &["tool-call", "get", id])?;
                *last.borrow_mut() = v.to_string();
                Ok(want
                    .contains(&v["status"].as_str().unwrap_or(""))
                    .then_some(v))
            },
            || last.borrow().clone(),
        )
    };
    let fake_llm = PortForward::start("fake-llm", 8080)?;
    let model_requests = || -> Result<usize> { Ok(fake_llm_call_list(fake_llm.local_port)?.len()) };
    let user_id = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{USER}'"
    ))?;

    // 1. One call: a real Job fetches the marker, the result is the tool's own output, and no model was asked.
    let asked_before = model_requests()?;
    let done = view(
        &narrow_key,
        &[
            "tool-call",
            "start",
            "--tool",
            "http_get",
            "--arguments",
            &get_args("tc-direct-1"),
            "--wait",
            "25",
        ],
    )?;
    let done = if done["status"] == "completed" {
        done
    } else {
        wait_status(
            &narrow_key,
            done["id"].as_str().unwrap_or_default(),
            &["completed"],
        )?
    };
    ensure!(
        done["is_error"] == false
            && done["result"]
                .as_str()
                .is_some_and(|r| r.contains("tc-direct-1") && r.contains("\"url\"")),
        "the call's result is the tool's output: {done}"
    );
    ensure!(
        done["tool"] == "http_get" && done["arguments"]["path"] == "/get?m=tc-direct-1",
        "{done}"
    );
    ensure!(
        model_requests()? == asked_before,
        "a direct tool call sent a request to the model provider"
    );
    // The call names the key that made it (id and name, never the key), so one user's clients can be told apart.
    ensure!(
        done["api_key"]["name"]
            .as_str()
            .is_some_and(|n| n.starts_with("toolcall-key-"))
            && done["api_key"]["id"].is_string(),
        "the call names its key: {done}"
    );
    ensure!(
        !done.to_string().contains("kcak_"),
        "a view never carries a key: {done}"
    );
    let narrow_key_id = done["api_key"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let id = done["id"].as_str().context("call id")?.to_string();
    let row = psql_scalar(&format!(
        "SELECT profile || '/' || started_by || '/' || tool_calls || '/' || principal::text FROM agent_run WHERE id = '{id}'"
    ))?;
    ensure!(
        row == format!("kubeclaw-tool-call/api/1/{user_id}"),
        "the call's run row: {row}"
    );
    ensure!(
        psql_scalar(&format!(
            "SELECT count(*) > 0 FROM authz_audit WHERE principal = '{user_id}' AND resource = 'tool:http_get' AND verdict = 'allow' AND agent_run_id = '{id}'"
        ))? == "t",
        "the tool call is audited under the key's user and this call"
    );

    // 2. The tool's own failure is a completed call with is_error; the next call works.
    let failed = view(
        &narrow_key,
        &[
            "tool-call",
            "start",
            "--tool",
            "http_get",
            "--arguments",
            r#"{"path":"/status/500"}"#,
            "--wait",
            "25",
        ],
    )?;
    let failed = if failed["status"] == "completed" {
        failed
    } else {
        wait_status(
            &narrow_key,
            failed["id"].as_str().unwrap_or_default(),
            &["completed"],
        )?
    };
    ensure!(
        failed["is_error"] == true
            && !failed["result"]
                .as_str()
                .unwrap_or_default()
                .contains("\"url\""),
        "a failing tool: {failed}"
    );

    // 3. The key's scope: a tool it does not name is refused before anything is looked up, and the key works nowhere else.
    let jobs_before = job_names()?;
    // The one exception (cycle C): a tool-scoped key may read its own restricted session view (`GET /v1/session`, what `whoami` calls).
    let (ok, who, err) = cli(&narrow_key, &["whoami"])?;
    ensure!(ok, "the narrow key reads its session view: {err}");
    ensure!(
        !who.contains("kcak_"),
        "the view never carries a key: {who}"
    );
    for tool in [GATED, UNGRANTED, "no_such_tool"] {
        let (ok, _, err) = cli(&narrow_key, &["tool-call", "start", "--tool", tool])?;
        ensure!(
            !ok && err.contains("key_scope"),
            "the narrow key calling {tool}: ok={ok} {err}"
        );
    }
    for args in [
        vec!["run", "list"],
        vec!["api-key", "list", "--username", USER],
        vec!["api-key", "list"],
    ] {
        let (ok, _, err) = cli(&narrow_key, &args)?;
        ensure!(
            !ok && err.contains("key_scope"),
            "the narrow key on {args:?}: ok={ok} {err}"
        );
    }
    let (ok, _, _) = cli(&narrow_key, &["tool-call", "list"])?;
    ensure!(ok, "the narrow key lists its user's tool calls");

    // 4. A scope never grants: the wide key names tools the user cannot use here, and each is the same refusal.
    //    (`UNGRANTED` is in the ceiling but not granted to the user; `GATED` needs approval and the call did not ask for approvals.)
    for tool in [UNGRANTED, GATED] {
        let (ok, _, err) = cli(
            &wide_key,
            &[
                "tool-call",
                "start",
                "--tool",
                tool,
                "--arguments",
                &get_args("tc-refused"),
            ],
        )?;
        ensure!(
            !ok && err.contains("tool_not_available"),
            "the wide key calling {tool}: ok={ok} {err}"
        );
    }
    ensure!(
        job_names()?.iter().all(|j| jobs_before.contains(j)),
        "a refused call created a Job"
    );

    // 5. Asked with approvals, the gated tool parks the call. The program's key cannot decide; the owner's approvals key approves
    //    and the call then runs.
    let parked = view(
        &wide_key,
        &[
            "tool-call",
            "start",
            "--tool",
            GATED,
            "--arguments",
            &get_args("tc-approved-5"),
            "--approvals",
        ],
    )?;
    let call_id = parked["id"].as_str().context("call id")?.to_string();
    let parked = wait_status(&wide_key, &call_id, &["waiting"])?;
    let approval = parked["pending_approval_id"]
        .as_str()
        .context("pending_approval_id")?
        .to_string();
    ensure!(
        job_names()?.iter().all(|j| jobs_before.contains(j)),
        "no Job runs before the decision"
    );
    let http = reqwest::blocking::Client::new();
    let approvals_api = |key: &str,
                         method: reqwest::Method,
                         path: &str,
                         body: Option<Value>|
     -> Result<(u16, Value)> {
        let mut req = http
            .request(method, format!("{}{path}", admin.addr))
            .bearer_auth(key)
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
    let (status, body) = approvals_api(
        &wide_key,
        reqwest::Method::GET,
        &format!("/v1/approvals/{approval}"),
        None,
    )?;
    ensure!(
        status == 403 && body["code"] == "key_scope",
        "the program's key on /v1/approvals: HTTP {status} {body}"
    );
    let (status, pending) = approvals_api(
        &owner_key,
        reqwest::Method::GET,
        &format!("/v1/approvals/{approval}"),
        None,
    )?;
    ensure!(
        status == 200
            && pending["status"] == "pending"
            && pending["arguments"].to_string().contains("tc-approved-5"),
        "the parked request as its owner sees it: HTTP {status} {pending}"
    );
    // The person deciding sees which key asked: the wide key, not the narrow one.
    let asked_by = pending["agent_run"]["api_key"]["id"]
        .as_str()
        .unwrap_or_default();
    ensure!(
        !asked_by.is_empty()
            && Some(asked_by) == parked["api_key"]["id"].as_str()
            && asked_by != narrow_key_id,
        "the approval names the key that asked: {pending}"
    );
    // The key that STARTED the call reads the parked request with its arguments (cycle E, O10); another key of the user gets 404.
    let (ok, out, err) = cli(&wide_key, &["tool-call", "approval", &call_id])?;
    ensure!(ok, "tool-call approval by the starting key: {err}");
    let mine: Value = serde_json::from_str(&out).context("tool-call approval output")?;
    ensure!(
        mine["id"] == approval.as_str()
            && mine["status"] == "pending"
            && mine["arguments"].to_string().contains("tc-approved-5"),
        "the starting key reads the arguments of its parked call: {mine}"
    );
    let (ok, out, _) = cli(&narrow_key, &["tool-call", "approval", &call_id])?;
    ensure!(
        !ok && !out.contains("tc-approved-5"),
        "another key of the user does not read them: {out}"
    );
    // It follows the call to its end on the event stream while the owner decides.
    let (follow, decided_by_owner) = std::thread::scope(|scope| -> Result<_> {
        let follower = scope.spawn(|| cli(&wide_key, &["tool-call", "events", &call_id]));
        let (status, decided) = approvals_api(
            &owner_key,
            reqwest::Method::POST,
            &format!("/v1/approvals/{approval}/decision"),
            Some(json!({"decision": "approve", "arguments_sha256": pending["arguments_sha256"]})),
        )?;
        let follow = follower
            .join()
            .map_err(|_| anyhow::anyhow!("the event follower panicked"))??;
        Ok((follow, (status, decided)))
    })?;
    let (status, decided) = decided_by_owner;
    ensure!(
        status == 200 && decided["status"] == "approved",
        "decision: HTTP {status} {decided}"
    );
    let (ok, out, err) = follow;
    ensure!(ok, "tool-call events ended with an error: {err}");
    let frames: Vec<Value> = out
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()
        .context("tool-call events prints NDJSON")?;
    let last = frames.last().context("no frame")?;
    ensure!(
        frames[0]["event"] == "snapshot"
            && last["event"] == "run.updated"
            && last["data"]["terminal"] == true
            && last["data"]["status"] == "completed",
        "the stream runs from a snapshot to the terminal update: {out}"
    );
    // (Whether the follower saw the approval resolve or only the run afterwards depends on when it connected: both are valid.)
    let done = wait_status(&wide_key, &call_id, &["completed"])?;
    ensure!(
        done["is_error"] == false
            && done["result"]
                .as_str()
                .is_some_and(|r| r.contains("tc-approved-5")),
        "the approved call: {done}"
    );

    // 6. Denied: the call completes with the refusal as an error result, and no Job ran.
    let jobs_before = job_names()?;
    let parked = view(
        &wide_key,
        &[
            "tool-call",
            "start",
            "--tool",
            GATED,
            "--arguments",
            &get_args("tc-denied-6"),
            "--approvals",
        ],
    )?;
    let call_id = parked["id"].as_str().context("call id")?.to_string();
    let parked = wait_status(&wide_key, &call_id, &["waiting"])?;
    let approval = parked["pending_approval_id"]
        .as_str()
        .context("pending_approval_id")?
        .to_string();
    let (_, pending) = approvals_api(
        &owner_key,
        reqwest::Method::GET,
        &format!("/v1/approvals/{approval}"),
        None,
    )?;
    let (status, _) = approvals_api(
        &owner_key,
        reqwest::Method::POST,
        &format!("/v1/approvals/{approval}/decision"),
        Some(json!({"decision": "deny", "arguments_sha256": pending["arguments_sha256"]})),
    )?;
    ensure!(status == 200, "deny: HTTP {status}");
    let done = wait_status(&wide_key, &call_id, &["completed", "failed"])?;
    ensure!(
        done["is_error"] == true
            && done["result"]
                .as_str()
                .is_some_and(|r| r.contains("declined") && !r.contains("\"url\"")),
        "the denied call: {done}"
    );
    ensure!(
        job_names()?.iter().all(|j| jobs_before.contains(j)),
        "a denied call created a Job"
    );

    // 7. Housekeeping by the caller and the operator's view. No model request was made for any of it.
    let listed = view(&narrow_key, &["tool-call", "list"])?;
    ensure!(
        listed.as_array().is_some_and(|a| a.len() == 4),
        "the user's four calls: {listed}"
    );
    let (ok, _, err) = cli(&narrow_key, &["tool-call", "delete", &id])?;
    ensure!(ok, "deleting a finished call: {err}");
    let (ok, _, _) = cli(&narrow_key, &["tool-call", "get", &id])?;
    ensure!(!ok, "a deleted call is gone");
    let runs = op(
        admin,
        &["agent-run", "list", "--profile", "kubeclaw-tool-call"],
        None,
    )?;
    ensure!(
        runs.contains(&call_id),
        "the operator sees the calls as runs of the reserved profile: {runs}"
    );
    ensure!(
        model_requests()? == asked_before,
        "tool calls sent requests to the model provider"
    );
    Ok(())
}

/// The first line of a `psql -tAc` answer to a statement with `RETURNING` (the command tag follows the row).
fn returning(sql: &str) -> Result<String> {
    Ok(psql_scalar(sql)?
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string())
}

/// A running `echo` capability task of `owner` with the external id `ext` and a target scope naming the echo upstream only; its id.
fn fixture_task(owner: &str, ext: &str) -> Result<String> {
    // `psql -tAc` prints the command tag after a RETURNING row: the id is the first line.
    let id = returning(&format!(
        "INSERT INTO task (source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
            origin_turn_id, description, deadline_at) \
         VALUES ('capability', 'echo', '{ext}', '{}', '{owner}', '{API_INSTANCE}', 'tcb', 'tcb', 'task-bound call e2e', \
            now() + interval '1 hour') RETURNING id",
        ext.to_ascii_lowercase()
    ))?;
    let scope = json!({"targets": [{"host": UPSTREAM_HOST, "ports": [8080]}]});
    psql_scalar(&format!(
        "UPDATE task SET target_scope = '{scope}'::jsonb, target_scope_root = id WHERE id = '{id}' RETURNING id"
    ))?;
    Ok(id)
}

/// Egress events of `reason` attributed to the run `run_id`.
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

#[test]
fn a_task_bound_call_runs_in_the_tasks_scope_for_its_subject() -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    sweep();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let original: Value = serde_json::from_str(&op(&admin, &["channel-instance", "get", API_INSTANCE], None).with_context(|| {
        format!("the system channel {API_INSTANCE} does not exist: the cluster needs KUBECLAW_AGENT_RUN_API=true (cluster-refresh.sh)")
    })?)?;
    let guard = Guard { admin, original };
    let admin = &guard.admin;

    // ---- the integration user, its grants and the API channel's ceiling ----
    let in_scope = format!("{IN_SCOPE_TOOL}:tool-http-get:e2e:echo-credentialed");
    let other = format!("{OTHER_TOOL}:tool-http-get:e2e:scope-other");
    // The engagement's capability must declare `uses.tasks`, or the task sweep cancels its tasks (`tasks_undeclared`).
    seed_e2e_fixture_with_capability_and(
        SEED_INSTANCE,
        USER,
        &["api:tool_calls", "task_call:echo"],
        &[("echo", ECHO_ENDPOINT, &[])],
        &[
            "--capability-uses",
            r#"echo:{"tasks":true}"#,
            "--register-tool",
            &in_scope,
            "--grant-tool",
            IN_SCOPE_TOOL,
            "--register-tool",
            &other,
            "--grant-tool",
            OTHER_TOOL,
        ],
    )?;
    op_file(
        admin,
        &["role", "put", ROLE],
        &json!({"permissions": [
            {"verb": "invoke", "resource": "api:tool_calls"},
            {"verb": "invoke", "resource": "task_call:echo"},
            {"verb": "invoke", "resource": format!("tool:{IN_SCOPE_TOOL}")},
            {"verb": "invoke", "resource": format!("tool:{OTHER_TOOL}")},
            {"verb": "invoke", "resource": "credential:echo-credentialed"},
            {"verb": "invoke", "resource": "credential:scope-other"},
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
        &api_instance_body(&guard.original, Some(ROLE)),
    )?;
    op(admin, &["user", "set-integration", USER, "on"], None)?;
    let key = {
        let name = unique("toolcall-key");
        let args = [
            "api-key",
            "create",
            "--name",
            name.as_str(),
            "--username",
            USER,
            "--token",
            admin.token.as_str(),
        ];
        let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &args, None)?;
        ensure!(
            ok && out.trim().starts_with("kcak_"),
            "api-key create: {err}"
        );
        out.trim().to_string()
    };
    let cli = |args: &[&str]| -> Result<(bool, String, String)> {
        let mut full = args.to_vec();
        full.extend(["--api-key", key.as_str()]);
        run_admin_cli(&admin.binary, &admin.addr, &full, None)
    };
    let view = |args: &[&str]| -> Result<Value> {
        let (ok, out, err) = cli(args)?;
        ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
        serde_json::from_str(&out).with_context(|| format!("not JSON: {out}"))
    };
    let finished = |v: Value| -> Result<Value> {
        let id = v["id"].as_str().context("call id")?.to_string();
        let last = std::cell::RefCell::new(v.to_string());
        wait_until(
            &format!("tool call {id} to end"),
            BUDGET,
            Duration::from_millis(500),
            || {
                let v = view(&["tool-call", "get", &id])?;
                *last.borrow_mut() = v.to_string();
                Ok((v["terminal"] == true).then_some(v))
            },
            || last.borrow().clone(),
        )
    };
    let start = |tool: &str, bound: Option<(&str, &str)>| -> Result<(bool, String, String)> {
        let mut args = vec![
            "tool-call",
            "start",
            "--tool",
            tool,
            "--arguments",
            r#"{"path":"/get"}"#,
            "--wait",
            "25",
        ];
        if let Some((capability, ext)) = bound {
            args.extend(["--bound-task-capability", capability, "--bound-task", ext]);
        }
        cli(&args)
    };
    let started = |tool: &str, bound: Option<(&str, &str)>| -> Result<Value> {
        let (ok, out, err) = start(tool, bound)?;
        ensure!(ok, "tool-call start {tool} {bound:?} failed: {err}");
        finished(serde_json::from_str(&out).with_context(|| format!("not JSON: {out}"))?)
    };

    // ---- the subject and its engagement ----
    let subject_name = unique("tcb-subject");
    let subject = returning(&format!(
        "INSERT INTO \"user\" (username, status) VALUES ('{subject_name}', 'active') RETURNING id"
    ))?;
    let ext = unique(&format!("{BOUND_PREFIX}eng"));
    let task = fixture_task(&subject, &ext)?;

    // 1. In scope: the upstream the scope names answers a bound call.
    let inside = started(IN_SCOPE_TOOL, Some(("echo", &ext)))?;
    ensure!(
        inside["status"] == "completed"
            && inside["result"]
                .as_str()
                .is_some_and(|r| r.contains("\"headers\"") && !r.contains(OUT_OF_SCOPE_NOTE)),
        "the in-scope bound call is answered by the upstream: {inside}"
    );
    ensure!(
        inside["bound_task"] == json!({"capability": "echo", "external_id": ext})
            && inside["subject"] == json!({"id": subject}),
        "the call names its task and its subject by id: {inside}"
    );
    let inside_id = inside["id"].as_str().unwrap_or_default().to_string();
    ensure!(
        psql_scalar(&format!("SELECT subject_principal::text || '/' || bound_task_id::text FROM agent_run WHERE id = '{inside_id}'"))?
            == format!("{subject}/{task}"),
        "the run records its subject and bound task"
    );

    // 2. Out of scope: the broker refuses the second entry for a bound call, with an egress event for the run.
    let outside = started(OTHER_TOOL, Some(("echo", &ext)))?;
    ensure!(
        outside["is_error"] == true
            && outside["result"]
                .as_str()
                .is_some_and(|r| r.contains(OUT_OF_SCOPE_NOTE)),
        "the out-of-scope bound call is refused by the scope: {outside}"
    );
    let outside_id = outside["id"].as_str().unwrap_or_default().to_string();
    let events = wait_until(
        "the out_of_scope egress event of the bound call",
        BUDGET,
        Duration::from_millis(500),
        || {
            let rows = run_events(admin, &outside_id, "out_of_scope")?;
            Ok((!rows.is_empty()).then_some(rows))
        },
        || format!("{:?}", run_events(admin, &outside_id, "out_of_scope")),
    )?;
    ensure!(
        events.iter().all(|e| e["entry"] == "scope-other"),
        "{events:?}"
    );

    // 3. The same call unbound is not refused: the refusal comes from the binding.
    let unbound = started(OTHER_TOOL, None)?;
    ensure!(
        unbound["result"]
            .as_str()
            .is_some_and(|r| !r.contains(OUT_OF_SCOPE_NOTE))
            && unbound["bound_task"].is_null(),
        "the unbound call is not scoped: {unbound}"
    );
    let unbound_id = unbound["id"].as_str().unwrap_or_default().to_string();

    // 4. No grant for the capability: 403; an unknown task: 404.
    let (ok, _, err) = start(IN_SCOPE_TOOL, Some(("other", &ext)))?;
    ensure!(
        !ok && err.contains("task_not_permitted"),
        "a capability without the grant: {err}"
    );
    let (ok, _, err) = start(IN_SCOPE_TOOL, Some(("echo", "tcb-no-such-task")))?;
    ensure!(
        !ok && err.contains("not_found") && err.contains("bound_task"),
        "an unknown task: {err}"
    );

    // 5. A task that has ended binds nothing.
    let ended_ext = unique(&format!("{BOUND_PREFIX}ended"));
    let ended = fixture_task(&subject, &ended_ext)?;
    psql_scalar(&format!(
        "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:e2e', cancel_reason = 'cancelled' \
         WHERE id = '{ended}' RETURNING id"
    ))?;
    let (ok, _, err) = start(IN_SCOPE_TOOL, Some(("echo", &ended_ext)))?;
    ensure!(!ok && err.contains("not_found"), "a cancelled task: {err}");

    // 6. Erasing the subject erases the calls bound to its tasks; the key user's own call stays.
    op(admin, &["user", "disable", &subject_name], None)?;
    op(admin, &["user", "erase", &subject_name], None)?;
    for id in [&inside_id, &outside_id] {
        ensure!(
            psql_scalar(&format!("SELECT count(*) FROM agent_run WHERE id = '{id}'"))? == "0",
            "the bound run {id} is erased with its subject"
        );
        let (ok, _, _) = cli(&["tool-call", "get", id])?;
        ensure!(!ok, "the erased call {id} is gone for the key user");
    }
    let still = view(&["tool-call", "get", &unbound_id])?;
    ensure!(
        still["id"] == unbound_id.as_str(),
        "the key user's unbound call is kept: {still}"
    );
    Ok(())
}
