// e2e/tests/agent_run_approvals.rs
//
// Approvals inside subagent runs (docs/specs/2026-11-24-v2-agent-run-approvals.md): a model-started run started from a turn with a user
// present may call an approval-gated registry tool. A BACKGROUND run parks (`agent_run.status = 'waiting'`, no lease) and its request is a
// durable row on `/v1/approvals` (`parked: true`, `agent_run: {id, profile, mode}`) that only the owner can approve; the decision requeues the
// run, which resumes on the next agent pass and runs the call once. A FOREGROUND run uses the parent turn's ordinary prompt (here the text
// `/approve CODE` path of channel-http, which declares no approval frames).
//
// fake-llm scripts the PARENT with `CALL_TOOL:`; a run's `task` text is its script (see subagents.rs). The tool is `http_get`, flagged
// `requires_approval = true` with a direct UPDATE (as structured_approvals.rs does; the guard resets it). The fixture principal gets a local
// password so the test can log in as the owner: an approval is visible and decidable only by the turn's own principal.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) built from this branch (migration 0078) and `--test-threads=1`.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "ara-user";
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "ara-http";
const ADMIN: &str = "ara-admin";
const ADMIN_PW: &str = "ara-admin-password-1";
const USER_PW: &str = "agent-run-approval-user-pw-1";
const BUDGET: Duration = Duration::from_secs(240);

struct Cleanup;

impl Cleanup {
    // Deletes ALL `source = 'agent'` task rows of the cluster: acceptable ONLY on the dedicated e2e cluster (as subagents.rs).
    fn sweep() {
        for sql in [
            "UPDATE tool_manifest SET requires_approval = false WHERE name = 'http_get'".to_string(),
            "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:e2e-cleanup', cancel_reason = 'e2e' WHERE source = 'agent' AND status = 'running'".to_string(),
            "DELETE FROM task WHERE source = 'agent'".to_string(),
            format!("DELETE FROM task_group WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM quota_bucket WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("agent_run_approvals cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

struct Env {
    adapter: ChannelHttpProcess,
    _cleanup: Cleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
    _coord_pf: PortForward,
    _credential_file: std::path::PathBuf,
}

fn env() -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    Cleanup::sweep();
    let grants = [
        "tool:kubeclaw/run_agent",
        "tool:kubeclaw/start_agent",
        "tool:kubeclaw/join_tasks",
        "tool:kubeclaw/cancel_task",
        "tool:kubeclaw/list_tasks",
        "agent:general",
        "tool:http_get",
    ];
    let extra = ["--register-tool", "http_get:tool-http-get:e2e:echo-passthrough", "--grant-tool", "http_get"];
    // Armed BEFORE the flag is set: a failure between the UPDATE and the end of `env()` still unflags http_get.
    let _cleanup = Cleanup;
    let credential = seed_e2e_fixture_with_capability_and(CHANNEL, USER, &grants, &[], &extra)?;
    let tag = psql_scalar("UPDATE tool_manifest SET requires_approval = true WHERE name = 'http_get'")?;
    ensure!(tag == "UPDATE 1", "flagging http_get: unexpected psql tag {tag:?}");
    let credential_file = write_temp_credential("ara", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(&binary, &format!("http://127.0.0.1:{}", coord_pf.local_port), CHANNEL, &credential_file)?;
    Ok(Env { adapter, _cleanup, _serial: serial, _coord_pf: coord_pf, _credential_file: credential_file })
}

/// The owner on the admin API: a logged-in session of the fixture principal.
struct Owner {
    admin: AdminSession,
    token: String,
    http: reqwest::blocking::Client,
}

/// Gives the fixture principal a password (idempotent) and logs in as it. Called again after a coordinator restart (the port-forward is new).
fn owner() -> Result<Owner> {
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let (ok, _, err) = run_admin_cli(&admin.binary, &admin.addr, &["user", "set-password", "--username", USER, "--token", &admin.token], Some(&format!("{USER_PW}\n")))?;
    ensure!(ok, "user set-password for {USER}: {err}");
    let http = reqwest::blocking::Client::new();
    let resp = http
        .post(format!("{}/v1/session", admin.addr))
        .json(&json!({"type": "local", "username": USER, "password": USER_PW}))
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST /v1/session")?;
    ensure!(resp.status().is_success(), "login as {USER}: HTTP {}", resp.status());
    let token = resp.json::<Value>()?["token"].as_str().context("no token in /v1/session")?.to_string();
    Ok(Owner { admin, token, http })
}

impl Owner {
    fn get(&self, path: &str) -> Result<(u16, Value)> {
        let r = self.http.get(format!("{}{path}", self.admin.addr)).bearer_auth(&self.token).timeout(Duration::from_secs(30)).send().with_context(|| format!("GET {path}"))?;
        let status = r.status().as_u16();
        Ok((status, r.json().unwrap_or(Value::Null)))
    }

    /// The pending approval objects of the owner.
    fn pending(&self) -> Result<Vec<Value>> {
        let (status, body) = self.get("/v1/approvals?status=pending")?;
        ensure!(status == 200, "GET /v1/approvals: HTTP {status} {body}");
        Ok(body["items"].as_array().cloned().unwrap_or_default())
    }

    fn decide(&self, id: &str, decision: &str, sha: &str) -> Result<(u16, Value)> {
        let r = self
            .http
            .post(format!("{}/v1/approvals/{id}/decision", self.admin.addr))
            .bearer_auth(&self.token)
            .json(&json!({"decision": decision, "arguments_sha256": sha}))
            .timeout(Duration::from_secs(40))
            .send()
            .context("POST /v1/approvals/:id/decision")?;
        let status = r.status().as_u16();
        Ok((status, r.json().unwrap_or(Value::Null)))
    }
}

fn wait_for<T>(what: &str, describe: impl Fn() -> String, probe: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    wait_until(what, BUDGET, Duration::from_millis(500), probe, describe)
}

fn fetch_task(marker: &str) -> String {
    format!("CALL_TOOL:http_get:{{\"path\":\"/get?m={marker}\"}}")
}

impl Env {
    fn agent_task_id(&self, conv: &str) -> Result<String> {
        let out = psql_scalar(&format!(
            "SELECT COALESCE(string_agg(t.id::text, ' ' ORDER BY t.created_at, t.id), '') FROM task t JOIN conversation c ON c.id = t.conversation_id \
             WHERE t.source = 'agent' AND c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv}'"
        ))?;
        out.split_whitespace().next().map(str::to_string).ok_or_else(|| anyhow!("no agent task row"))
    }

    /// Text approval prompts for http_get at /unsolicited.
    fn text_prompts(&self) -> Result<Vec<String>> {
        Ok(self
            .adapter
            .unsolicited()?
            .iter()
            .filter_map(|e| e["text"].as_str())
            .filter(|t| t.starts_with("Approval needed:") && t.contains("the tool http_get with these arguments:"))
            .map(str::to_string)
            .collect())
    }

    /// Starts a background run that calls the gated tool and waits for it to park: returns `(task id, run id)`.
    fn start_parked_run(&self, conv: &str, marker: &str) -> Result<(String, String)> {
        let call = json!({"profile": "general", "task": fetch_task(marker)});
        // In the background (180 s): the 60 s request timeout of `say` covers the whole channel-http reply, which is slow under load.
        let started = self.adapter.say_in_background(NATIVE_USER, conv, &format!("CALL_TOOL:kubeclaw/start_agent:{call}"), &unique("ara-key"));
        let task = wait_for("the agent task row", || "(no task yet)".to_string(), || Ok(self.agent_task_id(conv).ok()))?;
        let run = |col: &str| psql_scalar(&format!("SELECT {col} FROM agent_run WHERE task_id = '{task}'"));
        wait_for("the run to park (waiting, no lease)", || format!("{:?}", run("status")), || {
            Ok((run("status")? == "waiting" && run("owner_instance IS NULL AND lease_until IS NULL")? == "t").then_some(()))
        })?;
        let reply = started.join().map_err(|_| anyhow!("start_agent turn thread panicked"))??;
        ensure!(reply.contains("started: subagent general:"), "{reply}");
        let run_id = run("id::text")?;
        Ok((task, run_id))
    }
}

/// The pending object of the run's parked request, with the contract checked.
fn parked_item(owner: &Owner, run_id: &str, marker: &str) -> Result<Value> {
    let items = owner.pending()?;
    let item = items
        .iter()
        .find(|i| i["agent_run"]["id"] == run_id)
        .cloned()
        .ok_or_else(|| anyhow!("the parked request is not listed: {items:?}"))?;
    ensure!(item["parked"] == true && item["status"] == "pending", "parked flag/state: {item}");
    ensure!(item["tool"] == "http_get", "tool: {item}");
    ensure!(item["agent_run"]["profile"] == "general" && item["agent_run"]["mode"] == "background", "agent_run label: {item}");
    ensure!(item.get("arguments").is_none_or(|a| a.is_null()), "a list view must not carry arguments: {item}");
    let id = item["id"].as_str().unwrap_or_default();
    let (status, one) = owner.get(&format!("/v1/approvals/{id}"))?;
    ensure!(status == 200, "GET /v1/approvals/:id: HTTP {status} {one}");
    let args = one["arguments"].as_str().map(str::to_string).unwrap_or_else(|| one["arguments"].to_string());
    ensure!(args.contains(&format!("/get?m={marker}")), "the stored arguments of the parked call: {args}");
    Ok(item)
}

fn run_col(task: &str, col: &str) -> Result<String> {
    psql_scalar(&format!("SELECT {col} FROM agent_run WHERE task_id = '{task}'"))
}

/// Waits for the run to complete and its task to carry a result that includes the tool's output (the echoed marker).
fn await_completed_with(task: &str, marker: &str) -> Result<()> {
    wait_for("the run to complete", || format!("{:?}", run_col(task, "status")), || Ok((run_col(task, "status")? == "completed").then_some(())))?;
    let text = wait_for("the task to complete with the run's result", || "(no result yet)".to_string(), || {
        let t = psql_scalar(&format!("SELECT COALESCE(result_content->0->>'text', '') FROM task WHERE id = '{task}' AND status = 'completed'"))?;
        Ok((!t.is_empty()).then_some(t))
    })?;
    ensure!(text.contains(marker), "the tool ran and its output reached the result: {text}");
    ensure!(run_col(task, "approvals")? == "1", "one approval was parked: {:?}", run_col(task, "approvals"));
    Ok(())
}

/// A background run's gated call parks; the owner sees it on `/v1/approvals` (and no approval prompt frame or text is sent), approves it, and the
/// run resumes, runs the tool once and completes.
#[test]
fn a_background_run_parks_on_a_gated_tool_and_completes_when_approved() -> Result<()> {
    let env = env()?;
    let owner = owner()?;
    let conv = unique("ara-conv");
    let marker = "park-approve-4711";
    let (task, run_id) = env.start_parked_run(&conv, marker)?;
    let item = parked_item(&owner, &run_id, marker)?;
    let id = item["id"].as_str().unwrap_or_default().to_string();
    let sha = item["arguments_sha256"].as_str().unwrap_or_default().to_string();
    ensure!(env.text_prompts()?.is_empty(), "a background request must produce no approval prompt text");
    ensure!(run_col(&task, "parked_call IS NOT NULL")? == "t", "the parked call is stored on the run");

    let (status, body) = owner.decide(&id, "approve", &"0".repeat(64))?;
    ensure!(status == 409 && body["code"] == "arguments_mismatch", "wrong digest: HTTP {status} {body}");
    ensure!(run_col(&task, "status")? == "waiting", "a refused decision leaves the run waiting");

    let (status, body) = owner.decide(&id, "approve", &sha)?;
    ensure!(status == 200 && body["status"] == "approved" && body["resolution"] == "api", "decision: HTTP {status} {body}");
    await_completed_with(&task, marker)?;
    ensure!(run_col(&task, "parked_call IS NULL")? == "t", "the parked call was consumed");
    ensure!(env.text_prompts()?.is_empty(), "no approval prompt text was ever sent for a background request");
    ensure!(owner.pending()?.iter().all(|i| i["id"] != id.as_str()), "the decided request is no longer pending");
    let (status, closed) = owner.get(&format!("/v1/approvals/{id}"))?;
    ensure!(status == 200 && closed["status"] == "approved", "closed object: HTTP {status} {closed}");
    let (status, body) = owner.decide(&id, "approve", &sha)?;
    ensure!(status == 409 && body["code"] == "not_pending", "a repeat decision: HTTP {status} {body}");
    Ok(())
}

/// A coordinator restart while the run is parked loses nothing: the request is still listed (the snapshot is stored rows), the run is still
/// waiting, the decision requeues it and the new process completes the run.
#[test]
fn a_parked_request_survives_a_coordinator_restart() -> Result<()> {
    let env = env()?;
    let owner_before = owner()?;
    let conv = unique("ara-conv");
    let marker = "park-restart-4712";
    let (task, run_id) = env.start_parked_run(&conv, marker)?;
    let before = parked_item(&owner_before, &run_id, marker)?;
    let id = before["id"].as_str().unwrap_or_default().to_string();
    let sha = before["arguments_sha256"].as_str().unwrap_or_default().to_string();
    drop(owner_before);

    restart_deployment_and_wait_stable("coordinator", "app=coordinator")?;
    // Past a few agent passes: a waiting run is never leased, claimed or recovered, and the sweep on start keeps parked rows.
    std::thread::sleep(Duration::from_secs(10));
    ensure!(run_col(&task, "status")? == "waiting", "the run is still waiting after the restart: {:?}", run_col(&task, "status"));
    ensure!(run_col(&task, "resume_count")? == "0", "a park is not a resume");

    let owner_after = owner()?;
    let after = wait_for("the parked request to be listed after the restart", || "(not listed)".to_string(), || {
        Ok(owner_after.pending()?.into_iter().find(|i| i["id"] == id.as_str()))
    })?;
    ensure!(after["parked"] == true && after["agent_run"]["id"] == run_id.as_str() && after["status"] == "pending", "listed object: {after}");
    ensure!(after["arguments_sha256"] == sha.as_str(), "the digest is unchanged: {after}");
    let (status, one) = owner_after.get(&format!("/v1/approvals/{id}"))?;
    ensure!(status == 200 && one.to_string().contains(&format!("/get?m={marker}")), "arguments after the restart: HTTP {status} {one}");

    let (status, body) = owner_after.decide(&id, "approve", &sha)?;
    ensure!(status == 200 && body["status"] == "approved", "decision after the restart: HTTP {status} {body}");
    await_completed_with(&task, marker)?;
    ensure!(env.text_prompts()?.is_empty(), "no approval prompt text was ever sent for a background request");
    Ok(())
}

/// A parked request the owner DENIES: the run resumes with the decline text, the tool never runs and nothing reaches a channel.
#[test]
fn a_denied_parked_request_never_runs_the_tool() -> Result<()> {
    let env = env()?;
    let owner = owner()?;
    let conv = unique("ara-conv");
    let marker = "park-deny-4714";
    let (task, run_id) = env.start_parked_run(&conv, marker)?;
    let item = parked_item(&owner, &run_id, marker)?;
    let id = item["id"].as_str().unwrap_or_default().to_string();
    let sha = item["arguments_sha256"].as_str().unwrap_or_default().to_string();
    let (status, body) = owner.decide(&id, "deny", &sha)?;
    ensure!(status == 200 && body["status"] == "denied" && body["resolution"] == "api", "deny: HTTP {status} {body}");
    wait_for("the run to complete", || format!("{:?}", run_col(&task, "status")), || Ok((run_col(&task, "status")? == "completed").then_some(())))?;
    let text = wait_for("the task to complete with the run's result", || "(no result yet)".to_string(), || {
        let t = psql_scalar(&format!("SELECT COALESCE(result_content->0->>'text', '') FROM task WHERE id = '{task}' AND status = 'completed'"))?;
        Ok((!t.is_empty()).then_some(t))
    })?;
    ensure!(!text.contains(&format!("/get?m={marker}")), "a denied call must not run the tool: {text}");
    ensure!(env.text_prompts()?.is_empty(), "no approval prompt text was ever sent for a background request");
    Ok(())
}

/// A FOREGROUND run's gated call goes through the parent turn's normal prompt: here the text prompt (the adapter declares no approval frames)
/// answered with `/approve CODE` in the channel. The request is labelled with the run and is not parked.
#[test]
fn a_foreground_run_asks_through_the_parent_turn_and_runs_the_tool_once_approved() -> Result<()> {
    let env = env()?;
    let owner = owner()?;
    let conv = unique("ara-conv");
    let marker = "fg-approve-4713";
    let call = json!({"profile": "general", "task": fetch_task(marker)});
    let turn = env.adapter.say_in_background(NATIVE_USER, &conv, &format!("CALL_TOOL:kubeclaw/run_agent:{call}"), &unique("ara-key"));
    let prompt = wait_for("the text approval prompt for the run's http_get", || "(no prompt at /unsolicited)".to_string(), || Ok(env.text_prompts()?.into_iter().next()))?;
    ensure!(prompt.contains("This request comes from a subagent run"), "the prompt names the run: {prompt:?}");
    let code = approval_prompt_code(&prompt);
    ensure!(code.len() == 6, "no /approve code in the prompt: {prompt:?}");
    let items = owner.pending()?;
    let item = items.iter().find(|i| i["tool"] == "http_get").ok_or_else(|| anyhow!("the foreground request is not listed: {items:?}"))?;
    ensure!(item["agent_run"]["mode"] == "foreground" && item["agent_run"]["profile"] == "general", "agent_run label: {item}");
    ensure!(item["parked"] == false, "a foreground request is not parked: {item}");
    ensure!(item["agent_run"]["id"].as_str().is_some_and(|s| !s.is_empty()), "agent_run id: {item}");

    let (status, body) = env.adapter.say_raw(NATIVE_USER, &conv, &format!("/approve {code}"), &unique("ara-cmd"))?;
    ensure!(status < 500, "/approve: HTTP {status}: {body}");
    ensure!(body.contains("Approved."), "approve reply: {body}");
    let out = turn.join().map_err(|_| anyhow!("turn thread panicked"))??;
    ensure!(out.contains(marker), "the approved tool's output reached the turn: {out:?}");
    ensure!(
        psql_scalar(&format!("SELECT count(*) FROM agent_run WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' AND mode = 'foreground' AND status = 'completed'"))? == "1",
        "one completed foreground run"
    );
    Ok(())
}
