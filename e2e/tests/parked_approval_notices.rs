// e2e/tests/parked_approval_notices.rs
//
// Parked approval notices (docs/specs/2026-11-25-v2-parked-approval-notices.md): when a BACKGROUND subagent run parks on an approval-gated tool
// call (cycle 7), core queues an outbox row (migration 0080 `approval_notice`) and a worker (10 s tick, only while the channel instance has a live
// session) posts a `kubeclaw:` notice to the run's conversation: the tool, the profile, a 12-hex arguments fingerprint, `/deny CODE` and the expiry,
// and NO arguments (the privacy default). The owner answers `/deny CODE` in that conversation; `/approve CODE` is refused with a pointer to the
// approval UI in this mode. Deciding elsewhere (the API) after delivery posts one `resolved` follow-up.
//
// Covered here: (a) notice -> `/deny CODE` -> "Denied." -> the run ends with the denial; (c) an API decision after delivery -> one resolved notice.
// (b) the arguments mode (`KUBECLAW_APPROVAL_NOTICE_ARGUMENTS=true`: the notice shows the arguments and `/approve CODE` approves). It needs a
// coordinator env change plus two rollouts, so it is the LAST test of this file (named `z_...`; the file runs with --test-threads=1) and its
// guard restores the env and rolls out again. NOT covered here: the failed-code limiter, the off switch, erase and the lock-order races
// (crates/coordinator/tests/parked_approval_notices.rs and the store tests). The fixture is the one of agent_run_approvals.rs (http_get flagged `requires_approval`, the principal gets a local password).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) built from this branch (migration 0080) and `--test-threads=1`.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "pan-user";
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "pan-http";
const ADMIN: &str = "pan-admin";
const ADMIN_PW: &str = "pan-admin-password-1";
const USER_PW: &str = "parked-notice-user-pw-1";
const BUDGET: Duration = Duration::from_secs(240);

struct Cleanup;

impl Cleanup {
    // Deletes ALL `source = 'agent'` task rows of the cluster: acceptable ONLY on the dedicated e2e cluster (as subagents.rs).
    fn sweep() {
        for sql in [
            "UPDATE tool_manifest SET requires_approval = false WHERE name = 'http_get'".to_string(),
            "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:e2e-cleanup', cancel_reason = 'e2e' WHERE source = 'agent' AND status = 'running'".to_string(),
            "DELETE FROM task WHERE source = 'agent'".to_string(),
            format!("DELETE FROM approval_notice WHERE channel_instance = '{CHANNEL}'"),
            format!("DELETE FROM task_group WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM quota_bucket WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("parked_approval_notices cleanup failed ({sql}): {e:#}");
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
    let credential_file = write_temp_credential("pan", &credential);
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
    // No pooled connections: a keep-alive connection idle across a notice wait or a rollout-sized pause can be closed by the port-forward
    // or the server, and reqwest then fails the next request with "connection closed before message completed" instead of redialling.
    let http = reqwest::blocking::Client::builder().pool_max_idle_per_host(0).build()?;
    let resp = http
        .post(format!("{}/authenticate", admin.addr))
        .json(&json!({"type": "local", "username": USER, "password": USER_PW}))
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST /authenticate")?;
    ensure!(resp.status().is_success(), "login as {USER}: HTTP {}", resp.status());
    let token = resp.json::<Value>()?["token"].as_str().context("no token in /authenticate")?.to_string();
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
        let (status, body) = self.get("/v1/approvals?state=pending")?;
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

    /// The `kubeclaw:` texts channel-http received with no waiting request (the notices), oldest first.
    fn notices(&self) -> Result<Vec<String>> {
        Ok(self.adapter.unsolicited()?.iter().filter_map(|e| e["text"].as_str()).filter(|t| t.starts_with("kubeclaw: ")).map(str::to_string).collect())
    }

    /// The parked-request notices (`created`) naming http_get.
    fn parked_notices(&self) -> Result<Vec<String>> {
        Ok(self.notices()?.into_iter().filter(|t| t.contains("is waiting for your approval to call `http_get`")).collect())
    }

    /// The `resolved` follow-ups naming http_get.
    fn resolved_notices(&self) -> Result<Vec<String>> {
        Ok(self.notices()?.into_iter().filter(|t| t.starts_with("kubeclaw: The request to call `http_get` was ")).collect())
    }

    /// Waits until the outbox holds no row of this channel instance (a delivered row is deleted; a decided request's undelivered `created`
    /// row is dropped by the decision) and then a short settle (the rows are written in the decision transaction, so an empty outbox means every notice was posted).
    fn wait_outbox_drained(&self) -> Result<()> {
        wait_for("the approval_notice outbox to drain", || "(rows remain)".to_string(), || {
            Ok((psql_scalar(&format!("SELECT count(*) FROM approval_notice WHERE channel_instance = '{CHANNEL}'"))? == "0").then_some(()))
        })?;
        std::thread::sleep(Duration::from_secs(2));
        Ok(())
    }

    /// Starts a background run that calls the gated tool and waits for it to park: returns `(task id, run id)`.
    fn start_parked_run(&self, conv: &str, marker: &str) -> Result<(String, String)> {
        let call = json!({"profile": "general", "task": fetch_task(marker)});
        // In the background (180 s): the 60 s request timeout of `say` covers the whole channel-http reply, which is slow under load.
        let started = self.adapter.say_in_background(NATIVE_USER, conv, &format!("CALL_TOOL:kubeclaw/start_agent:{call}"), &unique("pan-key"));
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

const ARGS_ENV: &str = "KUBECLAW_APPROVAL_NOTICE_ARGUMENTS";

/// The value of an env var on the live coordinator Deployment ("" when absent).
fn live_env(name: &str) -> Result<String> {
    kubectl(&[
        "-n", NAMESPACE, "get", "deployment/coordinator", "-o",
        &format!("jsonpath={{.spec.template.spec.containers[0].env[?(@.name==\"{name}\")].value}}"),
    ])
    .map(|s| s.trim().to_string())
}

/// Sets (`Some`) or removes (`None`) the notice-arguments env on the coordinator and rolls it out, only when it differs. Called BEFORE any
/// port-forward to the coordinator is opened.
fn set_args_env(value: Option<&str>) -> Result<()> {
    let live = live_env(ARGS_ENV)?;
    let arg = match value {
        Some(v) if live != v => format!("{ARGS_ENV}={v}"),
        None if !live.is_empty() => format!("{ARGS_ENV}-"),
        _ => return Ok(()),
    };
    kubectl(&["-n", NAMESPACE, "set", "env", "deployment/coordinator", &arg]).context("kubectl set env on the coordinator")?;
    restart_deployment_and_wait_stable("coordinator", "app=coordinator")
}

/// Puts the coordinator's notice-arguments env back as it was, pass or fail.
struct RestoreArgsEnv {
    prior: String,
}
impl Drop for RestoreArgsEnv {
    fn drop(&mut self) {
        let prior = (!self.prior.is_empty()).then_some(self.prior.as_str());
        if let Err(e) = set_args_env(prior) {
            eprintln!("parked_approval_notices: FAILED to restore {ARGS_ENV}={:?}; later tests will misbehave: {e:#}", self.prior);
        }
    }
}

fn run_col(task: &str, col: &str) -> Result<String> {
    psql_scalar(&format!("SELECT {col} FROM agent_run WHERE task_id = '{task}'"))
}

/// Waits for the run to complete and its task to carry a result that includes the tool's output (the echoed marker). Reads `result_preview`, not
/// `result_content`: delivering the result to the parent conversation (a few seconds after the run ends) nulls `result_content`, and a test that
/// first waits for a notice (10 s worker tick) arrives after that.
fn await_completed_with(task: &str, marker: &str) -> Result<()> {
    wait_for("the run to complete", || format!("{:?}", run_col(task, "status")), || Ok((run_col(task, "status")? == "completed").then_some(())))?;
    let text = wait_for("the task to complete with the run's result", || "(no result yet)".to_string(), || {
        let t = psql_scalar(&format!("SELECT COALESCE(result_preview, '') FROM task WHERE id = '{task}' AND status = 'completed'"))?;
        Ok((!t.is_empty()).then_some(t))
    })?;
    ensure!(text.contains(marker), "the tool ran and its output reached the result: {text}");
    Ok(())
}

/// The code of a default-mode notice (`... reply: /deny CODE. Expires ...`), or empty.
fn notice_code(text: &str) -> String {
    text.split_once("/deny ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map(|c| c.trim_end_matches('.').to_string())
        .unwrap_or_default()
}

fn pending_item(owner: &Owner, run_id: &str) -> Result<Value> {
    owner.pending()?.into_iter().find(|i| i["agent_run"]["id"] == run_id).ok_or_else(|| anyhow!("the parked request is not listed"))
}

/// Checks the shape of the default-mode notice and returns its code.
fn check_notice(text: &str, sha: &str, marker: &str) -> Result<String> {
    ensure!(text.starts_with("kubeclaw: "), "wire prefix: {text:?}");
    ensure!(text.contains("(profile `general`)") && text.contains("`http_get`"), "profile and tool: {text:?}");
    ensure!(text.contains(&format!("arguments fingerprint `{}`", &sha[..12])), "the 12-hex fingerprint of the stored digest: {text:?}");
    ensure!(!text.contains(marker) && !text.contains("/get?m="), "the default notice must not show the arguments: {text:?}");
    ensure!(!text.contains("/approve"), "the default notice offers no /approve: {text:?}");
    ensure!(text.contains(" UTC."), "expiry: {text:?}");
    let code = notice_code(text);
    ensure!(code.len() == 6 && code.chars().all(|c| c.is_ascii_alphanumeric()), "a 6-character code in the notice: {text:?}");
    Ok(code)
}

/// (a) A background run parks; the conversation receives exactly one notice (code, fingerprint, no arguments); a wrong code and `/approve` do
/// nothing; `/deny CODE` from the owner denies, answers "Denied." and the run ends with the denial (the tool never runs).
#[test]
fn a_parked_run_posts_a_notice_and_deny_code_denies_it() -> Result<()> {
    let env = env()?;
    let owner = owner()?;
    let conv = unique("pan-conv");
    let marker = "notice-deny-5811";
    let (task, run_id) = env.start_parked_run(&conv, marker)?;
    let item = pending_item(&owner, &run_id)?;
    let id = item["id"].as_str().unwrap_or_default().to_string();
    let sha = item["arguments_sha256"].as_str().unwrap_or_default().to_string();
    ensure!(item.get("announced").is_some_and(Value::is_boolean), "ApprovalView carries `announced`: {item}");
    let text = wait_for("the parked-approval notice", || "(no notice at /unsolicited)".to_string(), || Ok(env.parked_notices()?.into_iter().next()))?;
    let code = check_notice(&text, &sha, marker)?;
    ensure!(!item.to_string().contains(&code), "the code is never in the approval view: {item}");
    wait_for("announced", || "(not announced)".to_string(), || Ok((pending_item(&owner, &run_id)?["announced"] == true).then_some(())))
        .context("the request is marked announced after delivery")?;
    ensure!(env.parked_notices()?.len() == 1, "exactly one notice: {:?}", env.parked_notices()?);

    // Nothing moves on a wrong code or on /approve in the default mode.
    let (_, body) = env.adapter.say_raw(NATIVE_USER, &conv, "/approve ZZZZZZ", &unique("pan-cmd"))?;
    ensure!(body.contains("No pending approval matches that code."), "wrong code: {body}");
    let (_, body) = env.adapter.say_raw(NATIVE_USER, &conv, &format!("/approve {code}"), &unique("pan-cmd"))?;
    ensure!(body.contains("Approve this request in the approval UI."), "/approve in the default mode: {body}");
    ensure!(run_col(&task, "status")? == "waiting" && pending_item(&owner, &run_id)?["state"] == "pending", "nothing was decided");

    let (status, body) = env.adapter.say_raw(NATIVE_USER, &conv, &format!("/deny {code}"), &unique("pan-cmd"))?;
    ensure!(status < 500 && body.contains("Denied."), "/deny: HTTP {status}: {body}");
    wait_for("the run to complete", || format!("{:?}", run_col(&task, "status")), || Ok((run_col(&task, "status")? == "completed").then_some(())))?;
    let result = wait_for("the task result", || "(no result yet)".to_string(), || {
        let t = psql_scalar(&format!("SELECT COALESCE(result_preview, '') FROM task WHERE id = '{task}' AND status = 'completed'"))?;
        Ok((!t.is_empty()).then_some(t))
    })?;
    ensure!(!result.contains(&format!("/get?m={marker}")), "a denied call must not run the tool: {result}");
    let (status, closed) = owner.get(&format!("/v1/approvals/{id}"))?;
    ensure!(status == 200 && closed["state"] == "denied" && closed["resolution"] == "channel", "closed object: HTTP {status} {closed}");
    ensure!(!closed.to_string().contains(&code), "the code is never in the closed view: {closed}");
    // A channel decision writes no follow-up (the decider got the reply).
    env.wait_outbox_drained()?;
    ensure!(env.resolved_notices()?.is_empty(), "no resolved notice after a channel decision: {:?}", env.resolved_notices()?);
    Ok(())
}

/// (c) The owner decides in the API after the notice was delivered: the conversation receives exactly one resolved notice and the approved run
/// completes.
#[test]
fn deciding_in_the_api_after_the_notice_posts_one_resolved_notice() -> Result<()> {
    let env = env()?;
    let owner = owner()?;
    let conv = unique("pan-conv");
    let marker = "notice-resolved-5812";
    let (task, run_id) = env.start_parked_run(&conv, marker)?;
    let item = pending_item(&owner, &run_id)?;
    let id = item["id"].as_str().unwrap_or_default().to_string();
    let sha = item["arguments_sha256"].as_str().unwrap_or_default().to_string();
    let text = wait_for("the parked-approval notice", || "(no notice at /unsolicited)".to_string(), || Ok(env.parked_notices()?.into_iter().next()))?;
    check_notice(&text, &sha, marker)?;
    wait_for("announced", || "(not announced)".to_string(), || Ok((pending_item(&owner, &run_id)?["announced"] == true).then_some(())))?;

    let (status, body) = owner.decide(&id, "approve", &sha)?;
    ensure!(status == 200 && body["state"] == "approved" && body["resolution"] == "api", "decision: HTTP {status} {body}");
    let resolved = wait_for("the resolved notice", || "(no resolved notice)".to_string(), || Ok(env.resolved_notices()?.into_iter().next()))?;
    ensure!(resolved == "kubeclaw: The request to call `http_get` was approved (in the approval UI).", "resolved text: {resolved:?}");
    await_completed_with(&task, marker)?;
    env.wait_outbox_drained()?;
    ensure!(env.resolved_notices()?.len() == 1, "exactly one resolved notice: {:?}", env.resolved_notices()?);
    ensure!(env.parked_notices()?.len() == 1, "the prompt was not repeated: {:?}", env.parked_notices()?);
    Ok(())
}

/// The code of an arguments-mode notice (`... To allow it, reply: /approve CODE. To refuse it, ...`), or empty.
fn approve_code(text: &str) -> String {
    text.split_once("To allow it, reply: /approve ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map(|c| c.trim_end_matches('.').to_string())
        .unwrap_or_default()
}

/// (b) The arguments mode: the notice shows the canonical arguments and offers `/approve CODE`; the owner's `/approve CODE` answers "Approved."
/// and the run resumes, runs the tool once and completes. Named `z_...` so it runs last (it restarts the coordinator twice).
#[test]
fn z_arguments_mode_notice_shows_the_arguments_and_approve_code_approves() -> Result<()> {
    // Guard first: it restores the env (and rolls out) after `env` below is dropped, whatever happens in between.
    let _restore = RestoreArgsEnv { prior: live_env(ARGS_ENV)? };
    set_args_env(Some("true"))?;
    // `env()` opens the port-forward and starts the adapter AFTER the rollout, so its session is established against the new coordinator.
    let env = env()?;
    let owner = owner()?;
    let conv = unique("pan-conv");
    let marker = "notice-approve-5813";
    let (task, run_id) = env.start_parked_run(&conv, marker)?;
    let item = pending_item(&owner, &run_id)?;
    let sha = item["arguments_sha256"].as_str().unwrap_or_default().to_string();
    let text = wait_for("the parked-approval notice", || "(no notice at /unsolicited)".to_string(), || Ok(env.parked_notices()?.into_iter().next()))?;
    ensure!(text.contains("with these arguments:") && text.contains(&format!("/get?m={marker}")), "the notice shows the canonical arguments: {text:?}");
    ensure!(text.contains(&format!("arguments fingerprint `{}`", &sha[..12])), "the fingerprint: {text:?}");
    ensure!(text.contains("To allow it, reply: /approve "), "the notice offers /approve: {text:?}");
    let code = approve_code(&text);
    ensure!(code.len() == 6 && code.chars().all(|c| c.is_ascii_alphanumeric()), "a 6-character code in the notice: {text:?}");
    ensure!(text.contains(&format!("To refuse it, reply: /deny {code}.")), "the notice offers /deny with the same code: {text:?}");

    let (status, body) = env.adapter.say_raw(NATIVE_USER, &conv, &format!("/approve {code}"), &unique("pan-cmd"))?;
    ensure!(status < 500 && body.contains("Approved."), "/approve: HTTP {status}: {body}");
    await_completed_with(&task, marker)?;
    let id = item["id"].as_str().unwrap_or_default();
    let (status, closed) = owner.get(&format!("/v1/approvals/{id}"))?;
    ensure!(status == 200 && closed["state"] == "approved" && closed["resolution"] == "channel", "closed object: HTTP {status} {closed}");
    Ok(())
}
