// e2e/tests/structured_approvals.rs
//
// Structured tool-call approvals (docs/specs/2026-11-20-v2-structured-approvals.md) against the real cluster and the
// real `reference/channel-http`: the `approval_request` / `approval_resolved` frames and the `POST /approval` control,
// the user API on the admin port (`/v1/approvals*`), the operator `approval deny`, and the unchanged text path.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` built from this branch (coordinator + migration 0070;
// `tool-http-get:e2e`) and `--test-threads=1`. The default approval expiry (120 s) is left alone.
//
// Seeding follows tool_approval.rs: `http_get` is flagged with a direct UPDATE of `tool_manifest.requires_approval`
// and a Drop guard resets it. The fixture principal is linked to the channel identity `e2e-user` and has no password;
// the API test gives that same user one with `kubeclaw-admin user set-password` and logs in as it, so the session's
// principal is the turn's principal (an approval is visible and decidable only by its own principal).
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "approval-admin";
const ADMIN_PW: &str = "approval-admin-password-1";
const USER_PW: &str = "structured-approval-user-pw-1";
const GET_CALL: &str = "CALL_TOOL:http_get:{\"path\":\"/get\"}";
const BUDGET: Duration = Duration::from_secs(60);

/// Resets what a test flagged and sweeps its conversations, pass or fail.
struct Guard {
    channel: String,
}

impl Guard {
    fn sweep(&self) {
        let ch = &self.channel;
        for sql in [
            "UPDATE tool_manifest SET requires_approval = false WHERE name = 'http_get'".to_string(),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{ch}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("structured_approvals cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.sweep();
    }
}

struct Env {
    adapter: ChannelHttpProcess,
    channel: String,
    _coord_pf: PortForward,
    _guard: Guard,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Env {
    /// `declare` makes channel-http declare `Features.approvals` (KUBECLAW_CHANNEL_DECLARE_APPROVALS=true).
    fn start(channel: &str, user: &str, declare: bool) -> Result<Env> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        ensure_control_plane()?;
        let _ring = shared_ring();
        let guard = Guard { channel: channel.to_string() };
        guard.sweep();
        let credential = seed_e2e_fixture_with_capability_and(
            channel,
            user,
            &[],
            &[],
            &[
                "--grant-tool",
                "http_get",
                "--register-tool",
                "http_get:tool-http-get:e2e:echo-passthrough",
            ],
        )?;
        let tag = psql_scalar("UPDATE tool_manifest SET requires_approval = true WHERE name = 'http_get'")?;
        ensure!(tag == "UPDATE 1", "flagging http_get: unexpected psql tag {tag:?}");
        let credential_file = write_temp_credential(&format!("structured-approval-{channel}"), &credential);
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let env: &[(&str, &str)] = if declare { &[("KUBECLAW_CHANNEL_DECLARE_APPROVALS", "true")] } else { &[] };
        let adapter = ChannelHttpProcess::start_with_env(
            &binary,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            channel,
            &credential_file,
            env,
        )?;
        Ok(Env {
            adapter,
            channel: channel.to_string(),
            _coord_pf: coord_pf,
            _guard: guard,
            _serial: serial,
        })
    }

    /// Posts `text` as the fixture user and keeps the whole SSE stream (named frames included) for inspection.
    fn stream(&self, conv: &str, text: &str) -> SseCollector {
        SseCollector::start(
            reqwest::blocking::Client::new()
                .post(format!("http://{}/message", self.adapter.http_addr))
                .json(&json!({"user": NATIVE_USER, "conversation": conv, "text": text, "idempotency_key": unique("sa-key")}))
                .timeout(Duration::from_secs(240)),
        )
    }

    /// `POST /approval` on channel-http: the adapter's `{accepted, text, error}`.
    fn approval_control(&self, conv: &str, id: &str, decision: &str, sha: &str) -> Result<Value> {
        let resp = reqwest::blocking::Client::new()
            .post(format!("http://{}/approval", self.adapter.http_addr))
            .json(&json!({
                "user": NATIVE_USER, "conversation_ref": conv, "approval_id": id,
                "decision": decision, "arguments_sha256": sha,
            }))
            .timeout(Duration::from_secs(30))
            .send()
            .context("POST /approval")?;
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        ensure!(status.is_success(), "POST /approval returned {status}: {body}");
        serde_json::from_str(&body).with_context(|| format!("POST /approval body was not JSON: {body}"))
    }

    /// The owner's reply to a text command (`/approve CODE`): the final event as `text + error`.
    fn command(&self, conv: &str, text: &str) -> Result<String> {
        let (status, body) = self.adapter.say_raw(NATIVE_USER, conv, text, &unique("sa-cmd"))?;
        ensure!(status < 500, "{text:?}: HTTP {status}: {body}");
        let last = parse_sse_events(&body).pop().unwrap_or(Value::Null);
        Ok(format!("{} {}", last["text"].as_str().unwrap_or_default(), last["error"].as_str().unwrap_or_default())
            .trim()
            .to_string())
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
}

/// The turn's final text: the SSE event with `done: true`.
fn wait_done(sse: &SseCollector) -> Result<String> {
    wait_until(
        "the turn's final SSE event",
        Duration::from_secs(90),
        Duration::from_millis(200),
        || {
            Ok(sse
                .events()
                .into_iter()
                .find(|(n, d)| n.is_empty() && d["done"] == true)
                .map(|(_, d)| d["text"].as_str().unwrap_or_default().to_string()))
        },
        || format!("{:?} (closed: {})", sse.events(), sse.is_closed()),
    )
}

fn audit_high_water() -> Result<i64> {
    psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .parse()
        .context("max(authz_audit.id)")
}

fn audit_count(hw: i64, reason: &str, verdict: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource = 'approval:http_get' AND reason = '{reason}' \
         AND verdict = '{verdict}' AND verb = 'invoke'"
    ))?
    .parse()
    .context("audit count")
}

/// The `via` of the single approval audit row after `hw` with this reason.
fn audit_via(hw: i64, reason: &str) -> Result<String> {
    psql_scalar(&format!(
        "SELECT via FROM authz_audit WHERE id > {hw} AND resource = 'approval:http_get' AND reason = '{reason}' \
         ORDER BY id DESC LIMIT 1"
    ))
}

fn sha_is_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A declared adapter gets one `approval_request` frame in place of the text prompt; `POST /approval` approves it
/// (a wrong digest is the single no-match reply and leaves it pending), `approval_resolved` follows, and the tool runs.
#[test]
fn frame_and_control_approve_runs_the_tool() -> Result<()> {
    ensure_control_plane()?;
    let env = Env::start("sa-frame", "sa-frame-user", true)?;
    let conv = unique("sa-conv");
    let hw = audit_high_water()?;

    let sse = env.stream(&conv, GET_CALL);
    let (req, _) = sse.wait_event("approval_request", 0, BUDGET)?;
    let id = req["approval"]["id"].as_str().unwrap_or_default().to_string();
    let sha = req["approval"]["arguments_sha256"].as_str().unwrap_or_default().to_string();
    ensure!(!id.is_empty(), "approval id missing: {req}");
    ensure!(sha_is_hex(&sha), "arguments_sha256 is not lowercase hex SHA-256: {req}");
    ensure!(req["approval"]["tool"] == "http_get", "tool: {req}");
    ensure!(req["arguments_json"].as_str().is_some_and(|a| a.contains("{\"path\":\"/get\"}")), "arguments_json: {req}");
    let prompt = req["prompt_text"].as_str().unwrap_or_default();
    let code = approval_prompt_code(prompt);
    ensure!(code.len() == 6, "prompt_text carries no /approve code: {prompt:?}");
    ensure!(sse.status() == Some(200), "stream status {:?}", sse.status());
    ensure!(env.text_prompts()?.is_empty(), "a declared adapter must get the frame instead of the text prompt");
    ensure!(!sse.is_closed(), "the turn must be blocked awaiting approval");

    // A digest that does not match is refused with the single no-match reply; the approval stays pending.
    let wrong = env.approval_control(&conv, &id, "approve", &"0".repeat(64))?;
    ensure!(wrong["accepted"] == false, "a wrong digest must not be accepted: {wrong}");
    // The vehicle reports the coordinator's coded error as text (as `/cancel` does), so match the code within it.
    ensure!(
        wrong["error"].as_str().unwrap_or_default().contains("no_pending_approval"),
        "wrong-digest error: {wrong}"
    );
    ensure!(!sse.is_closed(), "a refused control must not resolve the turn");

    let ok = env.approval_control(&conv, &id, "approve", &sha)?;
    ensure!(ok["accepted"] == true && ok["text"] == "Approved.", "approve reply: {ok}");
    let (resolved, _) = sse.wait_event("approval_resolved", 0, BUDGET)?;
    ensure!(
        resolved["approval_id"] == id.as_str() && resolved["state"] == "approved" && resolved["resolution"] == "channel",
        "approval_resolved: {resolved}"
    );
    let out = wait_done(&sse)?;
    ensure!(out.contains("url"), "the approved tool's output (httpbin /get echoes `url`) is missing: {out:?}");
    ensure!(env.text_prompts()?.is_empty(), "a declared adapter must never get the text prompt");
    ensure!(audit_count(hw, "approved", "allow")? == 1, "expected exactly one approved/allow audit row");
    ensure!(
        audit_via(hw, "approved")? == format!("channel:{}", env.channel),
        "audit via: {:?}",
        audit_via(hw, "approved")
    );
    Ok(())
}

/// The user API on the admin port, as the turn's own user: `snapshot`, then `approval.created`, a wrong digest is
/// `arguments_mismatch`, then the decision returns the recorded object and the stream sees `approval.resolved`.
#[test]
fn user_api_decides_and_stream_sees_created_then_resolved() -> Result<()> {
    ensure_control_plane()?;
    let user = "sa-api-user";
    let env = Env::start("sa-api", user, false)?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    // Give the fixture principal (the sender of the turn) a local password and log in as it.
    let (ok, _, err) = run_admin_cli(
        &admin.binary,
        &admin.addr,
        &["user", "set-password", "--username", user, "--token", &admin.token],
        Some(&format!("{USER_PW}\n")),
    )?;
    ensure!(ok, "user set-password for {user}: {err}");
    let http = reqwest::blocking::Client::new();
    let resp = http
        .post(format!("{}/authenticate", admin.addr))
        .json(&json!({"type": "local", "username": user, "password": USER_PW}))
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST /authenticate")?;
    ensure!(resp.status().is_success(), "login as {user}: HTTP {}", resp.status());
    let token = resp.json::<Value>()?["token"].as_str().context("no token in /authenticate")?.to_string();

    let events = SseCollector::start(
        http.get(format!("{}/v1/approvals/events", admin.addr))
            .bearer_auth(&token)
            .timeout(Duration::from_secs(240)),
    );
    let (snapshot, next) = events.wait_event("snapshot", 0, BUDGET)?;
    ensure!(events.status() == Some(200), "events stream status {:?}", events.status());
    ensure!(snapshot["items"].as_array().is_some_and(|a| a.is_empty()), "a fresh user has no pending approvals: {snapshot}");

    let conv = unique("sa-conv");
    let hw = audit_high_water()?;
    let h = env.adapter.say_in_background(NATIVE_USER, &conv, GET_CALL, &unique("sa-key"));
    let (created, next) = events.wait_event("approval.created", next, BUDGET)?;
    let id = created["id"].as_str().unwrap_or_default().to_string();
    let sha = created["arguments_sha256"].as_str().unwrap_or_default().to_string();
    ensure!(!id.is_empty() && sha_is_hex(&sha) && created["state"] == "pending", "approval.created: {created}");
    ensure!(created.get("arguments").is_none(), "the stream must never carry arguments: {created}");

    let decide = |decision: &str, sha: &str| -> Result<(u16, Value)> {
        let r = http
            .post(format!("{}/v1/approvals/{id}/decision", admin.addr))
            .bearer_auth(&token)
            .json(&json!({"decision": decision, "arguments_sha256": sha}))
            .timeout(Duration::from_secs(40))
            .send()
            .context("POST /v1/approvals/:id/decision")?;
        let status = r.status().as_u16();
        Ok((status, r.json().unwrap_or(Value::Null)))
    };
    let got = http
        .get(format!("{}/v1/approvals/{id}", admin.addr))
        .bearer_auth(&token)
        .timeout(Duration::from_secs(30))
        .send()
        .context("GET /v1/approvals/:id")?;
    ensure!(got.status().as_u16() == 200, "GET /v1/approvals/:id: HTTP {}", got.status());
    let pending: Value = got.json().context("GET /v1/approvals/:id body")?;
    let args = pending["arguments"].as_str().map(str::to_string).unwrap_or_else(|| pending["arguments"].to_string());
    ensure!(pending["state"] == "pending" && args == "{\"path\":\"/get\"}", "pending object must carry the arguments: {pending}");

    let (status, body) = decide("approve", &"0".repeat(64))?;
    ensure!(status == 409 && body["code"] == "arguments_mismatch", "wrong digest: HTTP {status} {body}");

    let (status, body) = decide("approve", &sha)?;
    ensure!(status == 200, "decision: expected 200 with the recorded object, got HTTP {status}: {body}");
    ensure!(body["id"] == id.as_str() && body["state"] == "approved" && body["resolution"] == "api", "recorded object: {body}");
    let (resolved, _) = events.wait_event("approval.resolved", next, BUDGET)?;
    ensure!(resolved["id"] == id.as_str() && resolved["state"] == "approved", "approval.resolved: {resolved}");

    let out = h.join().map_err(|_| anyhow!("background turn thread panicked"))??;
    ensure!(out.contains("url"), "the approved tool's output is missing: {out:?}");
    ensure!(audit_count(hw, "approved", "allow")? == 1, "expected exactly one approved/allow audit row");
    ensure!(audit_via(hw, "approved")? == "api", "audit via: {:?}", audit_via(hw, "approved"));
    // A decided approval no longer carries arguments.
    let closed: Value = http
        .get(format!("{}/v1/approvals/{id}", admin.addr))
        .bearer_auth(&token)
        .timeout(Duration::from_secs(30))
        .send()
        .context("GET /v1/approvals/:id after resolution")?
        .json()?;
    ensure!(closed["state"] == "approved" && closed.get("arguments").is_none_or(|a| a.is_null()), "resolved object: {closed}");
    // The decided approval is no longer decidable.
    let (status, body) = decide("approve", &sha)?;
    ensure!(status == 409 && body["code"] == "not_pending", "a repeat decision: HTTP {status} {body}");
    Ok(())
}

/// `kubeclaw-admin approval deny` (grant `admin:approvals`, held through the bootstrap admin's `admin:*`): the model
/// sees "An operator declined this tool call.", the audit reason is `operator_denied` and the via is `admin:<uuid>`.
#[test]
fn admin_cli_deny_reaches_the_model_as_operator_declined() -> Result<()> {
    ensure_control_plane()?;
    let env = Env::start("sa-admin", "sa-admin-user", true)?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let conv = unique("sa-conv");
    let hw = audit_high_water()?;
    let jobs_before = job_names()?;

    let sse = env.stream(&conv, GET_CALL);
    let (req, _) = sse.wait_event("approval_request", 0, BUDGET)?;
    let id = req["approval"]["id"].as_str().unwrap_or_default().to_string();
    ensure!(!id.is_empty(), "approval id missing: {req}");

    let denied = admin.json(&["approval", "deny", &id])?;
    ensure!(denied["state"] == "denied" && denied["resolution"] == "admin", "recorded object: {denied}");
    let (resolved, _) = sse.wait_event("approval_resolved", 0, BUDGET)?;
    ensure!(resolved["state"] == "denied" && resolved["resolution"] == "admin", "approval_resolved: {resolved}");
    let out = wait_done(&sse)?;
    ensure!(out.contains("An operator declined this tool call."), "operator-declined text missing: {out:?}");
    ensure!(!out.contains("\"url\""), "a denied call must not produce tool output: {out:?}");
    ensure!(audit_count(hw, "operator_denied", "deny")? == 1, "expected exactly one operator_denied/deny audit row");
    let via = audit_via(hw, "operator_denied")?;
    ensure!(via.starts_with("admin:") && via.len() == "admin:".len() + 36, "audit via: {via:?}");
    let new_jobs: Vec<_> = job_names()?.into_iter().filter(|j| !jobs_before.contains(j)).collect();
    ensure!(new_jobs.is_empty(), "a denied call created Job(s): {new_jobs:?}");
    // The operator surface lists the closed approval.
    let listed = admin.json(&["approval", "get", &id])?;
    ensure!(listed["state"] == "denied", "approval get: {listed}");
    Ok(())
}

/// An adapter that does not declare the feature is unchanged: no frames on the stream, the text prompt with the
/// `/approve` code at /unsolicited, and `/approve CODE` runs the tool.
#[test]
fn text_path_unchanged_without_the_feature() -> Result<()> {
    ensure_control_plane()?;
    let env = Env::start("sa-text", "sa-text-user", false)?;
    let conv = unique("sa-conv");
    let hw = audit_high_water()?;

    let sse = env.stream(&conv, GET_CALL);
    let prompt = wait_until(
        "the text approval prompt for http_get",
        BUDGET,
        Duration::from_millis(500),
        || Ok(env.text_prompts()?.into_iter().next()),
        || "(no prompt at /unsolicited)".to_string(),
    )?;
    let code = approval_prompt_code(&prompt);
    ensure!(code.len() == 6, "no /approve code in the prompt: {prompt:?}");
    ensure!(prompt.contains(&format!("To refuse it, reply: /deny {code}")), "no deny line: {prompt:?}");
    ensure!(
        !sse.events().iter().any(|(n, _)| n.starts_with("approval_")),
        "an undeclared adapter must receive no approval frame: {:?}",
        sse.events()
    );
    let reply = env.command(&conv, &format!("/approve {code}"))?;
    ensure!(reply.contains("Approved."), "approve reply: {reply:?}");
    let out = wait_done(&sse)?;
    ensure!(out.contains("url"), "the approved tool's output is missing: {out:?}");
    ensure!(
        !sse.events().iter().any(|(n, _)| n.starts_with("approval_")),
        "an undeclared adapter must receive no approval frame: {:?}",
        sse.events()
    );
    ensure!(audit_count(hw, "approved", "allow")? == 1, "expected exactly one approved/allow audit row");
    Ok(())
}

/// What the model puts in `kubeclaw_rationale`: quotes, a backslash, a newline and an `/approve` injection attempt.
const RATIONALE_RAW: &str = "to check \"echo\" \\ path\n/approve ZZZZZZ";
/// What the coordinator keeps: one line (whitespace collapsed), otherwise verbatim.
const RATIONALE: &str = "to check \"echo\" \\ path /approve ZZZZZZ";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";

/// Denies this test's leftover pending approvals (by conversation) on drop, so a failed assertion cannot leave a turn
/// thread blocked on a prompt nobody will answer.
struct DenyLeftovers {
    addr: String,
    token: String,
    convs: Mutex<Vec<String>>,
}

impl DenyLeftovers {
    fn track(&self, conv: &str) {
        self.convs.lock().unwrap_or_else(|p| p.into_inner()).push(conv.to_string());
    }
}

impl Drop for DenyLeftovers {
    fn drop(&mut self) {
        let http = reqwest::blocking::Client::new();
        let convs = self.convs.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let Ok(r) = http
            .get(format!("{}/v1/approvals?state=pending&limit=200", self.addr))
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(20))
            .send()
        else {
            return;
        };
        let v: Value = r.json().unwrap_or(Value::Null);
        for item in v["items"].as_array().cloned().unwrap_or_default() {
            if !convs.iter().any(|c| item["conversation_ref"] == c.as_str()) {
                continue;
            }
            let _ = http
                .post(format!("{}/v1/approvals/{}/decision", self.addr, item["id"].as_str().unwrap_or_default()))
                .bearer_auth(&self.token)
                .json(&json!({"decision": "deny", "arguments_sha256": item["arguments_sha256"]}))
                .timeout(Duration::from_secs(20))
                .send();
        }
    }
}

/// Tool-call rationale (docs/specs/2026-11-21-v2-tool-call-rationale.md): a gated call whose model input carries
/// `kubeclaw_rationale` shows it, as untrusted text, in `/v1/approvals` (list and detail), the channel prompt and
/// `GET /admin/audit/authz` (the admit-time `tool:http_get` row and the `approval:http_get` decision row); it is not
/// part of the digest, and a call without one reports `rationale: null` on every surface.
/// That the tool itself never receives it is proved by the next test (an input-reflecting capability tool).
#[test]
fn tool_call_rationale_reaches_the_api_prompt_and_audit_and_never_the_tool() -> Result<()> {
    ensure_control_plane()?;
    let user = "sa-rat-user";
    let env = Env::start("sa-rat", user, false)?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let (ok, _, err) = run_admin_cli(
        &admin.binary,
        &admin.addr,
        &["user", "set-password", "--username", user, "--token", &admin.token],
        Some(&format!("{USER_PW}\n")),
    )?;
    ensure!(ok, "user set-password for {user}: {err}");
    let http = reqwest::blocking::Client::new();
    let resp = http
        .post(format!("{}/authenticate", admin.addr))
        .json(&json!({"type": "local", "username": user, "password": USER_PW}))
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST /authenticate")?;
    ensure!(resp.status().is_success(), "login as {user}: HTTP {}", resp.status());
    let token = resp.json::<Value>()?["token"].as_str().context("no token in /authenticate")?.to_string();
    // Declared after `env` and `admin`, so it drops first and denies what a failed assertion left pending.
    let leftovers = DenyLeftovers { addr: admin.addr.clone(), token: token.clone(), convs: Mutex::new(Vec::new()) };
    let get = |path: &str| -> Result<Value> {
        let r = http
            .get(format!("{}{path}", admin.addr))
            .bearer_auth(&token)
            .timeout(Duration::from_secs(30))
            .send()
            .with_context(|| format!("GET {path}"))?;
        ensure!(r.status().is_success(), "GET {path}: HTTP {}", r.status());
        r.json().with_context(|| format!("GET {path} body"))
    };
    let decide_approve = |id: &str, sha: &str| -> Result<Value> {
        let r = http
            .post(format!("{}/v1/approvals/{id}/decision", admin.addr))
            .bearer_auth(&token)
            .json(&json!({"decision": "approve", "arguments_sha256": sha}))
            .timeout(Duration::from_secs(40))
            .send()
            .context("POST /v1/approvals/:id/decision")?;
        ensure!(r.status().as_u16() == 200, "decision: HTTP {}", r.status());
        r.json().context("decision body")
    };
    // The single pending approval of THIS conversation.
    let pending_for = |conv: &str| -> Result<Value> {
        wait_until(
            "exactly one pending approval for the conversation in GET /v1/approvals?state=pending",
            BUDGET,
            Duration::from_millis(500),
            || {
                let mine: Vec<Value> = get("/v1/approvals?state=pending&limit=200")?["items"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|i| i["conversation_ref"] == conv)
                    .collect();
                ensure!(mine.len() <= 1, "more than one pending approval for {conv}: {mine:?}");
                Ok(mine.into_iter().next())
            },
            || format!("(none pending for {conv})"),
        )
    };
    let prompt_with = |marker: &str| -> Result<String> {
        wait_until(
            "the text approval prompt carrying the marker",
            BUDGET,
            Duration::from_millis(500),
            || Ok(env.text_prompts()?.into_iter().find(|p| p.contains(marker))),
            || format!("(no prompt containing {marker:?} at /unsolicited)"),
        )
    };
    // Rows of `resource` after `hw`, counted by SQL the way `audit_count` does; `cond` is an extra predicate.
    let rows = |hw: i64, resource: &str, cond: &str| -> Result<i64> {
        psql_scalar(&format!(
            "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource = '{resource}' AND {cond}"
        ))?
        .parse()
        .context("authz_audit count")
    };
    let wait_rows = |hw: i64, resource: &str, cond: &str| -> Result<()> {
        wait_until(
            &format!("an authz_audit row for {resource} where {cond}"),
            BUDGET,
            Duration::from_millis(500),
            || Ok((rows(hw, resource, cond)? >= 1).then_some(())),
            || format!("(no such row after id {hw})"),
        )
    };
    let has_rationale = "rationale LIKE 'to check%' AND position('ZZZZZZ' in rationale) > 0";

    let hw = audit_high_water()?;

    // 1. A gated call with a hostile rationale.
    let conv = unique("sa-conv");
    leftovers.track(&conv);
    let call = format!(
        "CALL_TOOL:http_get:{}",
        json!({"path": "/get?m=with-rationale", "kubeclaw_rationale": RATIONALE_RAW})
    );
    ensure!(!call.contains('\n'), "the directive must be one line: {call:?}");
    let h = env.adapter.say_in_background(NATIVE_USER, &conv, &call, &unique("sa-key"));
    let listed = pending_for(&conv)?;
    let id = listed["id"].as_str().unwrap_or_default().to_string();
    let sha = listed["arguments_sha256"].as_str().unwrap_or_default().to_string();
    ensure!(!id.is_empty() && sha_is_hex(&sha), "listed approval: {listed}");
    ensure!(listed["rationale"] == RATIONALE, "rationale in GET /v1/approvals: {listed}");
    let detail = get(&format!("/v1/approvals/{id}"))?;
    ensure!(detail["rationale"] == RATIONALE, "rationale in GET /v1/approvals/:id: {detail}");
    let args = detail["arguments"].as_str().map(str::to_string).unwrap_or_else(|| detail["arguments"].to_string());
    ensure!(args == "{\"path\":\"/get?m=with-rationale\"}", "the arguments under review must not carry kubeclaw_rationale: {detail}");
    // The digest is the SHA-256 of exactly those arguments: the rationale is not part of it.
    let want_sha = psql_scalar(&format!("SELECT encode(sha256('{args}'::bytea), 'hex')"))?;
    ensure!(sha == want_sha, "arguments_sha256 {sha} is not the digest of {args}: {want_sha}");

    let prompt = prompt_with("m=with-rationale")?;
    let line = format!(
        "The assistant gave this reason (unverified): {}",
        serde_json::to_string(RATIONALE).context("encode the rationale")?
    );
    ensure!(prompt.lines().any(|l| l == line), "prompt lacks the one-line JSON-escaped rationale {line:?}: {prompt:?}");
    ensure!(
        prompt.lines().filter(|l| l.contains("/approve ")).count() == 2,
        "only the reason line (quoted text) and the real `To allow it, reply: /approve` line may mention /approve: {prompt:?}"
    );
    ensure!(
        !prompt.lines().any(|l| l.starts_with("/approve") || l.starts_with("/deny")),
        "the rationale produced a command line of its own: {prompt:?}"
    );
    let code = approval_prompt_code(&prompt);
    ensure!(code.len() == 6 && code != "ZZZZZZ", "the real approve code: {code:?}");
    ensure!(prompt.lines().filter(|l| *l == format!("To allow it, reply: /approve {code}")).count() == 1, "{prompt:?}");

    let decided = decide_approve(&id, &sha)?;
    ensure!(decided["rationale"] == RATIONALE && decided["state"] == "approved", "decision response: {decided}");
    let out = h.join().map_err(|_| anyhow!("background turn thread panicked"))??;
    ensure!(out.contains("url"), "the approved tool must still run (httpbin /get echoes `url`): {out:?}");
    let closed = get(&format!("/v1/approvals/{id}"))?;
    ensure!(closed["rationale"] == RATIONALE, "a resolved approval keeps its rationale: {closed}");

    // 2. The audit: the admit-time tool row and the approval decision row carry it (list-time rows are null, so look
    // for a non-null row, never a count). Polled, because the rows are written as the turn proceeds.
    wait_rows(hw, "approval:http_get", has_rationale)?;
    wait_rows(hw, "tool:http_get", has_rationale)?;
    let r = http
        .get(format!("{}/admin/audit/authz?resource=approval:http_get&limit=500", admin.addr))
        .bearer_auth(&admin.token)
        .timeout(Duration::from_secs(30))
        .send()
        .context("GET /admin/audit/authz")?;
    ensure!(r.status().is_success(), "GET /admin/audit/authz: HTTP {}", r.status());
    let v: Value = r.json().context("audit body")?;
    let items = v["items"].as_array().cloned().unwrap_or_default();
    ensure!(!items.is_empty() && items.iter().all(|row| row.get("rationale").is_some()), "every audit row carries `rationale`: {v}");
    ensure!(
        items.iter().any(|row| row["id"].as_i64().unwrap_or(0) > hw && row["rationale"] == RATIONALE),
        "the admin audit JSON shows no approval row with the rationale after id {hw}: {v}"
    );

    // 3. A second gated call without a rationale: null everywhere, and the tool still runs.
    let hw2 = audit_high_water()?;
    let conv2 = unique("sa-conv");
    leftovers.track(&conv2);
    let h2 = env.adapter.say_in_background(
        NATIVE_USER,
        &conv2,
        "CALL_TOOL:http_get:{\"path\":\"/get?m=without-rationale\"}",
        &unique("sa-key"),
    );
    let listed2 = pending_for(&conv2)?;
    let id2 = listed2["id"].as_str().unwrap_or_default().to_string();
    let sha2 = listed2["arguments_sha256"].as_str().unwrap_or_default().to_string();
    ensure!(id2 != id, "the second call must be a new approval: {listed2}");
    ensure!(listed2.get("rationale").is_some_and(Value::is_null), "rationale must be present and null: {listed2}");
    let detail2 = get(&format!("/v1/approvals/{id2}"))?;
    ensure!(detail2.get("rationale").is_some_and(Value::is_null), "detail rationale must be present and null: {detail2}");
    let prompt2 = prompt_with("m=without-rationale")?;
    ensure!(!prompt2.contains("The assistant gave this reason"), "a call without a rationale must have no reason line: {prompt2:?}");
    ensure!(!prompt.contains("m=without-rationale"), "the first prompt must be the first call's: {prompt:?}");
    let decided2 = decide_approve(&id2, &sha2)?;
    ensure!(decided2.get("rationale").is_some_and(Value::is_null), "decision rationale must be null: {decided2}");
    let out2 = h2.join().map_err(|_| anyhow!("background turn thread panicked"))??;
    ensure!(out2.contains("url"), "the second approved tool must run: {out2:?}");
    wait_rows(hw2, "approval:http_get", "rationale IS NULL")?;
    wait_rows(hw2, "tool:http_get", "rationale IS NULL")?;
    ensure!(rows(hw2, "approval:http_get", "rationale IS NOT NULL")? == 0, "an approval audit row of the second call carries a rationale");
    ensure!(rows(hw2, "tool:http_get", "rationale IS NOT NULL")? == 0, "a tool audit row of the second call carries a rationale");
    Ok(())
}

/// The property never reaches the tool: capability-echo's `echo_args` returns exactly the arguments it was sent. An
/// ungated call with `kubeclaw_rationale` reflects the same arguments as one without it, and the admit-time audit row
/// for `capability:echo/echo_args` carries the rationale. (Needs the capability-echo image built from this branch.)
#[test]
fn tool_call_rationale_is_stripped_before_a_capability_tool_sees_the_arguments() -> Result<()> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    ensure!(
        wait_for_deployment("capability-echo", Duration::from_secs(120)) == RolloutOutcome::Ready,
        "HARNESS_BROKEN: deployment/capability-echo never became Ready"
    );
    let channel = "sa-rat-echo";
    let guard = Guard { channel: channel.to_string() };
    guard.sweep();
    let credential = seed_e2e_fixture_with_capability_and(
        channel,
        "sa-rat-echo-user",
        &["capability:echo"],
        &[("echo", ECHO_ENDPOINT, &[])],
        &[],
    )?;
    let credential_file = write_temp_credential(&format!("structured-approval-{channel}"), &credential);
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &channel_http_binary()?,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        channel,
        &credential_file,
    )?;
    let hw = audit_high_water()?;
    let why = "proving what the tool receives";

    let plain = adapter.say(
        NATIVE_USER,
        &unique("sa-conv"),
        "CALL_TOOL:echo__echo_args:{\"text\":\"reflect-me\"}",
        &unique("sa-key"),
    )?;
    let with = adapter.say(
        NATIVE_USER,
        &unique("sa-conv"),
        &format!("CALL_TOOL:echo__echo_args:{}", json!({"text": "reflect-me", "kubeclaw_rationale": why})),
        &unique("sa-key"),
    )?;
    let reflected = "{\"text\":\"reflect-me\"}";
    ensure!(plain.contains(reflected), "control: echo_args must reflect its arguments: {plain:?}");
    ensure!(with.contains(reflected), "with a rationale, the tool must receive exactly the same arguments: {with:?}");
    ensure!(!with.contains("kubeclaw_rationale") && !with.contains(why), "the tool received the rationale: {with:?}");
    wait_until(
        "an admit-time audit row for capability:echo/echo_args carrying the rationale",
        BUDGET,
        Duration::from_millis(500),
        || {
            Ok((psql_scalar(&format!(
                "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource = 'capability:echo/echo_args' \
                 AND rationale = '{why}'"
            ))? != "0")
                .then_some(()))
        },
        || "(no such row)".to_string(),
    )?;
    drop(adapter);
    drop(serial);
    Ok(())
}
