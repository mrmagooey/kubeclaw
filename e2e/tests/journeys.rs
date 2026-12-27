// e2e/tests/journeys.rs
//
// User journeys: each test is ONE scripted conversation that crosses several components at once, where the per-feature files
// (turn.rs, tool_approval.rs, subagents.rs, usage_budgets.rs, ...) each prove one feature on a fresh conversation. A journey keeps
// the SAME conversation, user and adapter across its steps, so it also proves that the features compose: what one step leaves behind
// (history, tool rows, pending approvals, tasks, spend) is what the next step starts from.
//
// Who plays what:
//   - the USER is the test, talking through the real `reference/channel-http` adapter (`POST /message`, `/cancel`, `/delete`,
//     `GET /history`, `GET /unsolicited`) and, where a journey says so, through the signed-in user API on the admin listener
//     (`/v1/approvals*`, `/v1/activity*`), the surface a web UI uses;
//   - the MODEL is fake-llm, reached by the real coordinator through the real broker. A user message IS the model's script for that
//     turn (`CALL_TOOL:`, `CALL_TOOLS:`, `NARRATE_CALL_TOOL:`, `RECALL`, `DELAY_MS:`, `FAIL_STATUS:`, `RETRY_ONCE_429`; see
//     reference/fake-llm/src/lib.rs), and a subagent run is scripted by its task text;
//   - the OPERATOR is the test again, through the real `kubeclaw-admin` CLI and the admin REST API;
//   - tools are real Jobs (`tool-http-get`, `tool-slow`) and the capability is the real `capability-echo` Deployment.
//
// The journeys:
//   1. a_research_session_...        chat, parallel tool + capability calls, an approval answered in chat, an approval refused through
//                                    the user API, foreground subagents, recall, history, and the operator's view of it all.
//   2. background_work_...           a background subagent and a scheduled turn run while the user keeps chatting; a second run is
//                                    cancelled; the conversation is deleted at the end and its task rows are erased in place.
//   3. the_operator_steps_in_...     revoke a tool, set and lift a budget, deny a pending approval, disable and re-enable the user,
//                                    each between two messages of one conversation.
//   4. faults_do_not_poison_...      a 429, a failing model call, a failing tool, a cancelled turn and a coordinator restart, with the
//                                    conversation checked after each.
//   5. a_voice_conversation_...      a voice note is transcribed (speech-to-text through the broker), a tool runs, the answer is
//                                    spoken (text-to-speech) and delivered as an attachment, all in one thread.
//   6. a_capability_works_in_the_... a capability reports a background task from a tool call, then acts for the user on its own
//                                    (delegated LLM call, progress note, completion) while the user keeps chatting.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) with the images built from this branch, and must run
// with `--test-threads=1`. Nothing here needs a host fixture, so the file runs on any shard.
//
// Shared state: every journey owns its channel instance and user (named `journey-*`) and its own registry tool names
// (`journey_gated`, `journey_slow`), so flagging `requires_approval` never touches a tool another file uses. `Cleanup` sweeps a
// journey's rows before it starts and when it ends, pass or fail.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

/// The channel-native identity the fixture links to the journey's user (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "journey-admin";
const ADMIN_PW: &str = "journey-admin-password-1";
const USER_PW: &str = "journey-user-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
/// `tool-http-get` under a name only this file uses, flagged `requires_approval` by the journeys that want a gate.
const GATED: &str = "journey_gated";
/// `tool-slow` as a FOREGROUND tool under a name only this file uses (a subagent run is never offered a background registry tool).
const SLOW: &str = "journey_slow";
const BUDGET: Duration = Duration::from_secs(90);

/// Sweeps one journey's rows. Conversations take their messages, turns, tasks and approvals with them.
struct Cleanup {
    instance: &'static str,
    user: &'static str,
}

impl Cleanup {
    fn sweep(&self) {
        let (ch, user) = (self.instance, self.user);
        for sql in [
            format!("UPDATE tool_manifest SET requires_approval = false WHERE name = '{GATED}'"),
            format!(
                "DELETE FROM role WHERE name LIKE 'schedule-invoke-%' AND EXISTS (SELECT 1 FROM schedule s \
                 WHERE s.channel_instance_id = '{ch}' AND role.name LIKE 'schedule-invoke-' || s.id::text || '-%')"
            ),
            format!("DELETE FROM schedule WHERE channel_instance_id = '{ch}'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{ch}'"),
            format!("DELETE FROM usage_budget WHERE user_id IN (SELECT id FROM \"user\" WHERE username = '{user}')"),
            format!("DELETE FROM llm_usage WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{user}')"),
            format!("DELETE FROM llm_usage_daily WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{user}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("journeys cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.sweep();
    }
}

/// What a journey asks of its fixture.
#[derive(Default, Clone, Copy)]
struct Cast {
    /// Register `capability-echo` and grant it.
    echo: bool,
    /// Register and grant `GATED`, flagged `requires_approval`.
    gated: bool,
    /// Register and grant `SLOW` (manifest timeout raised to 300 s).
    slow: bool,
    /// Grant the subagent tools and the `general` profile.
    agents: bool,
    /// Grant `kubeclaw/schedule_turn` and `kubeclaw/list_schedules`.
    schedules: bool,
    /// The adapter declares `tool_events`, so a `done` event carries `tool_failures`.
    tool_events: bool,
    /// Grant `kubeclaw/read_attachment` and `kubeclaw/speak`.
    voice: bool,
    /// `capability-echo` may report background tasks and call the LLM for them; grant `kubeclaw/list_tasks` and `llm:chat`.
    tasks: bool,
}

/// The adapter half of a stage: it is rebuilt after a coordinator restart (its port-forwards die with the old Pod).
struct Line {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
}

impl Line {
    fn open(instance: &str, credential_file: &std::path::Path, tool_events: bool) -> Result<Line> {
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start_with_env(
            &channel_http_binary()?,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            instance,
            credential_file,
            &[(
                "KUBECLAW_CHANNEL_DECLARE_TOOL_EVENTS",
                if tool_events { "true" } else { "false" },
            )],
        )?;
        Ok(Line {
            adapter,
            _coord_pf: coord_pf,
        })
    }
}

/// One journey's world: a seeded channel instance and user, the adapter, and the operator's session.
struct Stage {
    instance: &'static str,
    user: &'static str,
    line: Line,
    admin: AdminSession,
    /// The channel instance's credential (the adapter's, also what the blob listener accepts).
    credential: String,
    credential_file: std::path::PathBuf,
    cast: Cast,
    _cleanup: Cleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Stage {
    fn open(instance: &'static str, user: &'static str, cast: Cast) -> Result<Stage> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        ensure_control_plane()?;
        let _ring = shared_ring();
        let cleanup = Cleanup { instance, user };
        cleanup.sweep();

        let mut grants: Vec<&str> = vec![];
        let mut caps: Vec<(&str, &str, &[&str])> = vec![];
        let mut extra: Vec<&str> = vec![
            "--register-tool",
            "http_get:tool-http-get:e2e:echo-passthrough",
            "--grant-tool",
            "http_get",
        ];
        let gated = format!("{GATED}:tool-http-get:e2e:echo-passthrough");
        let slow = format!("{SLOW}:tool-slow:e2e:");
        if cast.echo {
            ensure!(
                wait_for_deployment("capability-echo", Duration::from_secs(120))
                    == RolloutOutcome::Ready,
                "HARNESS_BROKEN: deployment/capability-echo never became Ready"
            );
            grants.push("capability:echo");
            caps.push(("echo", ECHO_ENDPOINT, &[]));
        }
        if cast.gated {
            extra.extend(["--register-tool", gated.as_str(), "--grant-tool", GATED]);
        }
        if cast.slow {
            extra.extend(["--register-tool", slow.as_str(), "--grant-tool", SLOW]);
        }
        if cast.agents {
            grants.extend([
                "tool:kubeclaw/run_agent",
                "tool:kubeclaw/start_agent",
                "tool:kubeclaw/list_tasks",
                "tool:kubeclaw/cancel_task",
                "agent:general",
            ]);
        }
        if cast.schedules {
            extra.extend([
                "--grant-tool",
                "kubeclaw/schedule_turn",
                "--grant-tool",
                "kubeclaw/list_schedules",
            ]);
        }
        if cast.voice {
            extra.extend([
                "--grant-tool",
                "kubeclaw/read_attachment",
                "--grant-tool",
                "kubeclaw/speak",
            ]);
        }
        if cast.tasks {
            grants.extend(["tool:kubeclaw/list_tasks", "llm:chat"]);
            extra.extend(["--capability-uses", r#"echo:{"tasks":true,"chat":true}"#]);
        }
        let credential =
            seed_e2e_fixture_with_capability_and(instance, user, &grants, &caps, &extra)?;
        if cast.gated {
            let tag = psql_scalar(&format!(
                "UPDATE tool_manifest SET requires_approval = true WHERE name = '{GATED}'"
            ))?;
            ensure!(
                tag == "UPDATE 1",
                "flagging {GATED}: unexpected psql tag {tag:?}"
            );
        }
        if cast.slow {
            psql_scalar(&format!(
                "UPDATE tool_manifest SET timeout_seconds = 300 WHERE name = '{SLOW}'"
            ))?;
        }
        let credential_file = write_temp_credential(instance, &credential);
        let line = Line::open(instance, &credential_file, cast.tool_events)?;
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        Ok(Stage {
            instance,
            user,
            line,
            admin,
            credential: credential.trim().to_string(),
            credential_file,
            cast,
            _cleanup: cleanup,
            _serial: serial,
        })
    }

    /// A new adapter and port-forward, after the coordinator Pod was replaced.
    fn reconnect(&mut self) -> Result<()> {
        self.line = Line::open(self.instance, &self.credential_file, self.cast.tool_events)?;
        self.admin = admin_session(ADMIN, ADMIN_PW)?;
        Ok(())
    }

    fn adapter(&self) -> &ChannelHttpProcess {
        &self.line.adapter
    }

    /// The user sends `text` and waits for the turn's terminal event.
    fn done(&self, conv: &str, text: &str) -> Result<Value> {
        self.adapter()
            .say_done(NATIVE_USER, conv, text, &unique("jr-key"))
            .with_context(|| format!("turn for {text:?}"))
    }

    /// The user sends `text` with one attached file and waits for the turn's terminal event.
    fn done_with(&self, conv: &str, text: &str, mime: &str, bytes: &[u8]) -> Result<Value> {
        use base64::Engine;
        let resp = reqwest::blocking::Client::new()
            .post(format!("http://{}/message", self.adapter().http_addr))
            .json(&json!({
                "user": NATIVE_USER,
                "conversation": conv,
                "text": text,
                "idempotency_key": unique("jr-key"),
                "attachments": [{"mime": mime, "data_base64": base64::engine::general_purpose::STANDARD.encode(bytes)}],
            }))
            .timeout(Duration::from_secs(60))
            .send()
            .context("POST /message with an attachment")?;
        let status = resp.status();
        let body = resp.text()?;
        ensure!(
            status.is_success(),
            "channel-http returned {status}: {body}"
        );
        parse_sse_events(&body)
            .into_iter()
            .find(|e| e["done"] == true)
            .ok_or_else(|| anyhow!("no done event: {body}"))
    }

    /// The user sends `text`; the turn must end without an error, and its text is returned.
    fn say(&self, conv: &str, text: &str) -> Result<String> {
        let done = self.done(conv, text)?;
        let reply = done["text"].as_str().unwrap_or_default().to_string();
        // channel-http renders a failed turn's End as the text `Error { code: .., message: .. }`.
        ensure!(
            done.get("error").is_none_or(Value::is_null) && !reply.starts_with("Error {"),
            "the turn for {text:?} ended in an error: {done}"
        );
        Ok(reply)
    }

    /// The user sends `text` and does not wait: the handle yields the turn's final text.
    fn say_bg(&self, conv: &str, text: &str) -> std::thread::JoinHandle<Result<String>> {
        self.adapter()
            .say_in_background(NATIVE_USER, conv, text, &unique("jr-key"))
    }

    /// A message the turn refuses or fails: the terminal event rendered as `text + error`.
    fn refused(&self, conv: &str, text: &str) -> Result<String> {
        let (status, body) = self
            .adapter()
            .say_raw(NATIVE_USER, conv, text, &unique("jr-key"))?;
        ensure!(status < 500, "{text:?}: HTTP {status}: {body}");
        let last = parse_sse_events(&body).pop().unwrap_or(Value::Null);
        Ok(format!(
            "{} {}",
            last["text"].as_str().unwrap_or_default(),
            last["error"]
        )
        .trim()
        .to_string())
    }

    /// `kubeclaw-admin <args>` as the operator; stdout must be JSON.
    fn op(&self, args: &[&str]) -> Result<Value> {
        self.admin.json(args)
    }

    /// `kubeclaw-admin <args>` as the operator, for a verb that prints no JSON.
    fn op_ok(&self, args: &[&str], stdin: Option<&str>) -> Result<String> {
        let mut full = args.to_vec();
        full.extend(["--token", &self.admin.token]);
        let (ok, out, err) = run_admin_cli(&self.admin.binary, &self.admin.addr, &full, stdin)?;
        ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
        Ok(out)
    }

    /// An authenticated request on the admin listener.
    fn api(
        &self,
        method: reqwest::Method,
        token: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value)> {
        let mut req = reqwest::blocking::Client::new()
            .request(method, format!("{}{path}", self.admin.addr))
            .bearer_auth(token)
            .timeout(Duration::from_secs(40));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .with_context(|| format!("admin listener {path}"))?;
        let status = resp.status().as_u16();
        Ok((status, resp.json().unwrap_or(Value::Null)))
    }

    /// Gives the journey's user a local password and signs it in on the admin listener, as a web UI would.
    fn sign_in_user(&self) -> Result<String> {
        self.op_ok(
            &["user", "set-password", "--username", self.user],
            Some(&format!("{USER_PW}\n")),
        )?;
        let resp = reqwest::blocking::Client::new()
            .post(format!("{}/v1/session", self.admin.addr))
            .json(&json!({"type": "local", "username": self.user, "password": USER_PW}))
            .timeout(Duration::from_secs(30))
            .send()
            .context("POST /v1/session")?;
        ensure!(
            resp.status().is_success(),
            "login as {}: HTTP {}",
            self.user,
            resp.status()
        );
        Ok(resp.json::<Value>()?["token"]
            .as_str()
            .context("no token in /v1/session")?
            .to_string())
    }

    /// A long-lived SSE stream on the admin listener.
    fn stream(&self, token: &str, path: &str) -> Result<SseCollector> {
        let sse = SseCollector::start(
            reqwest::blocking::Client::new()
                .get(format!("{}{path}", self.admin.addr))
                .bearer_auth(token)
                .timeout(Duration::from_secs(900)),
        );
        sse.wait_event("snapshot", 0, BUDGET)
            .with_context(|| format!("the snapshot of {path}"))?;
        ensure!(sse.status() == Some(200), "{path}: HTTP {:?}", sse.status());
        Ok(sse)
    }

    /// The stored tool-result texts of the conversation, oldest first.
    fn tool_rows(&self, conv: &str) -> Result<Vec<String>> {
        let out = psql_scalar(&format!(
            "SELECT COALESCE(string_agg(m.content->0->>'content', E'\\x1f' ORDER BY m.id), '') FROM message m \
             JOIN conversation c ON c.id = m.conversation_id \
             WHERE c.channel_instance_id = '{}' AND c.conversation_ref = '{conv}' AND m.role = 'tool'",
            self.instance
        ))?;
        Ok(out
            .split('\u{1f}')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// `GET /history` of the conversation through the adapter: `(status, messages)`.
    fn history(&self, conv: &str) -> Result<(u16, Vec<Value>)> {
        let resp = reqwest::blocking::Client::new()
            .get(format!("http://{}/history", self.adapter().http_addr))
            .query(&[("conversation", conv)])
            .timeout(Duration::from_secs(30))
            .send()
            .context("GET /history")?;
        let status = resp.status().as_u16();
        let body: Value = resp.json().unwrap_or(Value::Null);
        Ok((
            status,
            body["messages"].as_array().cloned().unwrap_or_default(),
        ))
    }

    /// Waits for an approval prompt for `tool` at /unsolicited past index `skip`: `(approve code, next skip)`.
    fn wait_prompt(&self, tool: &str, skip: usize) -> Result<(String, usize)> {
        let needle = format!("the tool {tool} with these arguments:");
        let (text, next) = wait_until(
            &format!("an approval prompt for {tool}"),
            BUDGET,
            Duration::from_millis(500),
            || {
                let ends = self.adapter().unsolicited()?;
                Ok(ends.iter().enumerate().skip(skip).find_map(|(i, e)| {
                    let t = e["text"].as_str()?;
                    (t.starts_with("Approval needed:") && t.contains(&needle))
                        .then(|| (t.to_string(), i + 1))
                }))
            },
            || self.describe_unsolicited(),
        )?;
        let code = approval_prompt_code(&text);
        ensure!(!code.is_empty(), "no /approve code in the prompt: {text:?}");
        Ok((code, next))
    }

    fn describe_unsolicited(&self) -> String {
        self.adapter()
            .unsolicited()
            .map(|v| Value::Array(v).to_string())
            .unwrap_or_else(|e| format!("(/unsolicited unreadable: {e:#})"))
    }

    /// Waits for an unsolicited End past index `skip` whose text satisfies `wanted`.
    fn wait_unsolicited(
        &self,
        what: &str,
        skip: usize,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<String> {
        wait_until(
            what,
            Duration::from_secs(150),
            Duration::from_millis(500),
            || {
                Ok(self
                    .adapter()
                    .unsolicited()?
                    .iter()
                    .skip(skip)
                    .find_map(|e| e["text"].as_str().filter(|t| wanted(t)).map(str::to_string)))
            },
            || self.describe_unsolicited(),
        )
    }

    /// The operator's usage report row for the journey's user.
    fn usage_row(&self) -> Result<Option<Value>> {
        let (status, report) = self.api(
            reqwest::Method::GET,
            &self.admin.token,
            "/admin/usage?group_by=user",
            None,
        )?;
        ensure!(status == 200, "GET /admin/usage: HTTP {status} {report}");
        Ok(report["rows"].as_array().and_then(|rows| {
            rows.iter()
                .find(|r| r["key"].as_str() == Some(self.user))
                .cloned()
        }))
    }
}

fn join(h: std::thread::JoinHandle<Result<String>>) -> Result<String> {
    h.join()
        .map_err(|_| anyhow!("background turn thread panicked"))?
}

/// The rows of a `kubeclaw-admin ... list` output: the CLI prints a page's items, either bare or under `items`.
fn items(listing: &Value) -> Result<&Vec<Value>> {
    listing
        .as_array()
        .or_else(|| listing["items"].as_array())
        .with_context(|| format!("not a listing: {listing}"))
}

fn fetch(tool: &str, marker: &str) -> String {
    format!("CALL_TOOL:{tool}:{{\"path\":\"/get?m={marker}\"}}")
}

fn audit_high_water() -> Result<i64> {
    psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .parse()
        .context("max(authz_audit.id)")
}

/// Audit rows after `hw` for the gated tool's approval with this reason and verdict.
fn approval_audit(hw: i64, reason: &str, verdict: &str) -> Result<String> {
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource = 'approval:{GATED}' AND reason = '{reason}' AND verdict = '{verdict}'"
    ))
}

// ---------- journey 1 ----------
//
// channel-http -> coordinator -> broker -> fake-llm, two tool Jobs and capability-echo in one model step, the approval gate answered
// from chat and from the user API, two foreground subagent runs, then the operator's read side (usage, approvals, conversations,
// activity). The user's signed-in streams (`/v1/activity/events`, `/v1/approval-events`) stay open for the whole conversation.
#[test]
fn a_research_session_uses_tools_approvals_and_subagents_in_one_conversation() -> Result<()> {
    let stage = Stage::open(
        "journey-research",
        "journey-researcher",
        Cast {
            echo: true,
            gated: true,
            agents: true,
            ..Cast::default()
        },
    )?;
    let conv = unique("jr-research");
    let token = stage.sign_in_user()?;
    let activity = stage.stream(&token, "/v1/activity/events")?;
    let approvals = stage.stream(&token, "/v1/approval-events")?;
    let hw = audit_high_water()?;
    let ended = |n: usize| {
        activity
            .events()
            .iter()
            .filter(|(name, d)| name == "turn.ended" && d["outcome"] == "completed")
            .count()
            >= n
    };

    // 1. Plain chat.
    let opening = format!("hello, I am planning a trip {}", unique("jr"));
    ensure!(
        stage.say(&conv, &opening)? == format!("echo: {opening}"),
        "the opening reply is the model's echo"
    );

    // 2. One model step calls a registry tool (a Job, through the broker's egress) and a capability tool together.
    let batch = json!([
        {"name": "http_get", "input": {"path": "/get?m=jr-flights-1"}},
        {"name": "echo__echo", "input": {"text": "jr-hotels-2"}},
    ]);
    let reply = stage.say(&conv, &format!("CALL_TOOLS:{batch}"))?;
    ensure!(
        reply.starts_with("tool result received"),
        "the model answered from the tool results: {reply}"
    );
    let rows = stage.tool_rows(&conv)?;
    ensure!(rows.len() == 2, "one stored result per call: {rows:?}");
    ensure!(
        rows[0].contains("jr-flights-1") && rows[1].contains("jr-hotels-2"),
        "results are stored in call order: {rows:?}"
    );

    // 3. A gated tool: the model narrates, the prompt reaches the user out of band, the user approves in chat.
    let h = stage.say_bg(
        &conv,
        &format!(
            "NARRATE_CALL_TOOL:Let me look that up.|{GATED}:{{\"path\":\"/get?m=jr-visa-3\"}}"
        ),
    );
    let (created, next) = approvals.wait_event("approval.created", 0, BUDGET)?;
    ensure!(
        created["status"] == "pending" && created.get("arguments").is_none(),
        "approval.created: {created}"
    );
    let (code, prompts_seen) = stage.wait_prompt(GATED, 0)?;
    ensure!(!h.is_finished(), "the turn waits for the user's decision");
    let ack = stage.refused(&conv, &format!("/approve {code}"))?;
    ensure!(ack.contains("Approved."), "the /approve reply: {ack:?}");
    let out = join(h)?;
    ensure!(
        out.contains("jr-visa-3"),
        "the approved call ran and its output reached the model: {out:?}"
    );
    let (resolved, next) = approvals.wait_event("approval.resolved", next, BUDGET)?;
    ensure!(
        resolved["id"] == created["id"] && resolved["status"] == "approved",
        "approval.resolved: {resolved}"
    );

    // 4. The same tool again: this time the user refuses it from the signed-in API (what an approval UI does).
    let jobs_before = job_names()?;
    let h = stage.say_bg(&conv, &fetch(GATED, "jr-secret-4"));
    let (created, next) = approvals.wait_event("approval.created", next, BUDGET)?;
    let id = created["id"].as_str().context("approval id")?.to_string();
    let (status, pending) = stage.api(
        reqwest::Method::GET,
        &token,
        &format!("/v1/approvals/{id}"),
        None,
    )?;
    ensure!(
        status == 200 && pending["arguments"].to_string().contains("jr-secret-4"),
        "the pending approval shows its arguments: {pending}"
    );
    let (status, decided) = stage.api(
        reqwest::Method::POST,
        &token,
        &format!("/v1/approvals/{id}/decision"),
        Some(json!({"decision": "deny", "arguments_sha256": created["arguments_sha256"]})),
    )?;
    ensure!(
        status == 200 && decided["status"] == "denied" && decided["resolution"] == "api",
        "decision: HTTP {status} {decided}"
    );
    let out = join(h)?;
    ensure!(
        out.contains("The user declined this tool call.") && !out.contains("\"url\""),
        "the model is told the user refused: {out:?}"
    );
    let (resolved, _) = approvals.wait_event("approval.resolved", next, BUDGET)?;
    ensure!(
        resolved["id"] == id.as_str() && resolved["status"] == "denied",
        "approval.resolved: {resolved}"
    );
    let new_jobs: Vec<_> = job_names()?
        .into_iter()
        .filter(|j| !jobs_before.contains(j))
        .collect();
    ensure!(
        new_jobs.is_empty(),
        "a refused call created Job(s): {new_jobs:?}"
    );
    // The stale chat code of the refused call no longer works.
    let (stale, _) = stage.wait_prompt(GATED, prompts_seen)?;
    let late = stage.refused(&conv, &format!("/approve {stale}"))?;
    ensure!(
        !late.contains("Approved."),
        "a decided approval cannot be approved again from chat: {late:?}"
    );

    // 5. The model fans out two foreground subagents; each run fetches with the user's own tool grant.
    let runs = json!([
        {"name": "kubeclaw/run_agent", "input": {"profile": "general", "task": fetch("http_get", "jr-museums-5")}},
        {"name": "kubeclaw/run_agent", "input": {"profile": "general", "task": fetch("http_get", "jr-trains-6")}},
    ]);
    stage.say(&conv, &format!("CALL_TOOLS:{runs}"))?;
    let rows = stage.tool_rows(&conv)?;
    let reports: Vec<&String> = rows
        .iter()
        .filter(|r| r.starts_with("[subagent run "))
        .collect();
    ensure!(reports.len() == 2, "one report per run: {rows:?}");
    ensure!(
        reports[0].contains("jr-museums-5") && reports[1].contains("jr-trains-6"),
        "each run's fetch is in its report: {reports:?}"
    );
    ensure!(
        reports.iter().all(|r| r.contains("finished: completed;")),
        "{reports:?}"
    );

    // 6. After all of that the model is still sent the conversation from its first message.
    ensure!(
        stage.say(&conv, "RECALL")? == opening,
        "RECALL returns the opening message"
    );

    // The user's own view: history through the adapter, activity through the API.
    let (status, messages) = stage.history(&conv)?;
    ensure!(status == 200, "GET /history: HTTP {status}");
    ensure!(
        messages[0]["role"] == "user" && messages[0]["text"] == opening.as_str(),
        "history opens with the first message: {messages:?}"
    );
    let last = messages.last().context("history is empty")?;
    ensure!(
        last["role"] == "assistant" && last["text"] == opening.as_str(),
        "history ends with the recall reply: {last}"
    );
    ensure!(
        messages
            .iter()
            .filter(|m| m["role"] == "user")
            .all(|m| m["native_identity"] == NATIVE_USER),
        "{messages:?}"
    );
    wait_until(
        "six completed turns on the activity stream",
        BUDGET,
        Duration::from_millis(300),
        || Ok(ended(6).then_some(())),
        || {
            format!(
                "{:?}",
                activity
                    .events()
                    .iter()
                    .map(|(n, _)| n.clone())
                    .collect::<Vec<_>>()
            )
        },
    )?;
    let tools: Vec<String> = activity
        .events()
        .iter()
        .filter(|(n, _)| n == "tool.started")
        .filter_map(|(_, d)| d["tool"].as_str().map(str::to_string))
        .collect();
    for want in ["http_get", "echo__echo", GATED, "kubeclaw/run_agent"] {
        ensure!(
            tools.iter().any(|t| t == want),
            "the activity stream lacks tool.started for {want}: {tools:?}"
        );
    }
    ensure!(
        activity.events().iter().any(|(n, d)| n == "tool.started"
            && d["tool"] == "http_get"
            && d["run_id"].is_string()),
        "a subagent run's inner tool call carries its run_id"
    );

    // The operator's view.
    let row = wait_until(
        "usage for the user",
        BUDGET,
        Duration::from_millis(500),
        || {
            Ok(stage
                .usage_row()?
                .filter(|r| r["calls"].as_i64() >= Some(10)))
        },
        || format!("{:?}", stage.usage_row()),
    )?;
    ensure!(row["tokens"].as_i64() > Some(0), "usage row: {row}");
    let listed = stage.op(&["approval", "list", "--user", stage.user])?;
    let mut states: Vec<&str> = items(&listed)?
        .iter()
        .filter_map(|a| a["status"].as_str())
        .collect();
    states.sort_unstable();
    ensure!(
        states == ["approved", "denied"],
        "the operator lists both decisions: {listed}"
    );
    ensure!(
        approval_audit(hw, "approved", "allow")? == "1",
        "one approved/allow audit row"
    );
    ensure!(
        psql_scalar(&format!("SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource = 'approval:{GATED}' AND verdict = 'deny'"))? == "1",
        "one deny audit row for the refused call"
    );
    let convs = stage.op_ok(
        &[
            "conversation",
            "ls",
            "--channel-instance",
            stage.instance,
            "--ref",
            &conv,
        ],
        None,
    )?;
    let lines: Vec<&str> = convs.lines().filter(|l| l.contains(&conv)).collect();
    ensure!(
        lines.len() == 1 && lines[0].contains(stage.instance),
        "the operator finds the conversation: {convs:?}"
    );
    Ok(())
}

// ---------- journey 2 ----------
//
// The scheduler, the agent-run worker and the foreground turn loop all act on ONE conversation while the user keeps typing: a
// background subagent (its tool is a real 20 s Job) and a scheduled turn are in flight, plain chat is answered meanwhile, both
// results arrive as unsolicited turns, a second run is cancelled, and `POST /delete` erases the lot.
#[test]
fn background_work_and_a_schedule_finish_while_the_user_keeps_chatting() -> Result<()> {
    let stage = Stage::open(
        "journey-background",
        "journey-multitasker",
        Cast {
            slow: true,
            agents: true,
            schedules: true,
            ..Cast::default()
        },
    )?;
    let conv = unique("jr-background");
    let task_status = |id: &str| {
        psql_scalar(&format!(
            "SELECT status || '/' || delivery_status FROM task WHERE id = '{id}'"
        ))
    };
    let agent_tasks = || -> Result<Vec<String>> {
        let out = psql_scalar(&format!(
            "SELECT COALESCE(string_agg(t.id::text, ' ' ORDER BY t.created_at, t.id), '') FROM task t JOIN conversation c ON c.id = t.conversation_id \
             WHERE t.source = 'agent' AND c.channel_instance_id = '{}' AND c.conversation_ref = '{conv}'",
            stage.instance
        ))?;
        Ok(out.split_whitespace().map(str::to_string).collect())
    };

    let opening = format!("good morning {}", unique("jr"));
    ensure!(stage.say(&conv, &opening)? == format!("echo: {opening}"));
    let seen = stage.adapter().unsolicited()?.len();

    // 1. The model starts a background run whose tool takes 20 s, and asks for a turn 25 s from now.
    let started = stage.say(
        &conv,
        &format!(
            "CALL_TOOL:kubeclaw/start_agent:{}",
            json!({"profile": "general", "task": format!("CALL_TOOL:{SLOW}:{{\"seconds\":20}}")})
        ),
    )?;
    ensure!(started.contains("started: subagent general:"), "{started}");
    let slow_task = agent_tasks()?
        .into_iter()
        .next()
        .context("no agent task row")?;
    let fire_at = chrono::Utc::now() + chrono::Duration::seconds(25);
    let scheduled = stage.say(
        &conv,
        &format!(
            "CALL_TOOL:kubeclaw/schedule_turn:{}",
            json!({"payload": fetch("http_get", "jr-reminder-7"), "at": fire_at.to_rfc3339()})
        ),
    )?;
    let schedule_id = first_json_object(&scheduled)?["schedule_id"]
        .as_str()
        .context("no schedule_id")?
        .to_string();

    // 2. Neither blocks the conversation: chat is answered at once, and the model can see what is in flight.
    ensure!(stage.say(&conv, "are you still there?")? == "echo: are you still there?");
    ensure!(
        task_status(&slow_task)? == "running/none",
        "the chat reply came while the run was still going: {:?}",
        task_status(&slow_task)
    );
    let listed = stage.say(&conv, "CALL_TOOL:kubeclaw/list_tasks:{}")?;
    ensure!(
        listed.contains(&slow_task),
        "list_tasks shows the running task: {listed}"
    );
    let listed = stage.say(&conv, "CALL_TOOL:kubeclaw/list_schedules:{}")?;
    ensure!(
        listed.contains(&schedule_id),
        "list_schedules shows the schedule: {listed}"
    );

    // 3. Both results reach the user without being asked for: the run's report and the scheduled turn's fetch.
    let report = stage.wait_unsolicited("the background run's follow-up turn", seen, |t| {
        t.contains("[background task ")
    })?;
    ensure!(report.contains("from subagent general"), "{report}");
    ensure!(
        task_status(&slow_task)? == "completed/delivered",
        "{:?}",
        task_status(&slow_task)
    );
    stage.wait_unsolicited("the scheduled turn", seen, |t| t.contains("jr-reminder-7"))?;
    ensure!(
        chrono::Utc::now() >= fire_at,
        "the schedule fired before its time"
    );

    // 4. A second run is started and cancelled by the model; the operator sees one task completed and one cancelled.
    let after = stage.adapter().unsolicited()?.len();
    let started = stage.say(&conv, "CALL_TOOL:kubeclaw/start_agent:{\"profile\":\"general\",\"task\":\"DELAY_\\u004dS:60000 hold\"}")?;
    ensure!(started.contains("started: subagent general:"), "{started}");
    let held_task = agent_tasks()?
        .into_iter()
        .find(|t| *t != slow_task)
        .context("no second agent task")?;
    let cancelled = stage.say(
        &conv,
        &format!(
            "CALL_TOOL:kubeclaw/cancel_task:{}",
            json!({"task_id": held_task})
        ),
    )?;
    ensure!(cancelled.contains("cancelled"), "{cancelled}");
    ensure!(
        task_status(&held_task)? == "cancelled/none",
        "{:?}",
        task_status(&held_task)
    );
    let tasks = stage.op(&["task", "list", "--user", stage.user])?;
    let status_of = |id: &str| {
        items(&tasks).ok().and_then(|rows| {
            rows.iter()
                .find(|t| t["id"] == id)
                .map(|t| t["status"].clone())
        })
    };
    ensure!(
        status_of(&slow_task) == Some(json!("completed"))
            && status_of(&held_task) == Some(json!("cancelled")),
        "task list: {tasks}"
    );

    // 5. The model was sent the whole thread throughout, and the user can erase it.
    ensure!(
        stage.say(&conv, "RECALL")? == opening,
        "RECALL returns the opening message"
    );
    let (status, messages) = stage.history(&conv)?;
    ensure!(
        status == 200
            && messages.iter().any(|m| m["text"]
                .as_str()
                .is_some_and(|t| t.contains("jr-reminder-7"))),
        "{messages:?}"
    );
    let deleted = reqwest::blocking::Client::new()
        .post(format!("http://{}/delete", stage.adapter().http_addr))
        .json(&json!({"conversation": conv}))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /delete")?;
    ensure!(
        deleted.status().is_success(),
        "POST /delete: HTTP {}",
        deleted.status()
    );
    ensure!(
        stage.history(&conv)?.0 == 404,
        "the deleted conversation has no history"
    );
    // The task rows stay as tombstones with nothing of the conversation left on them.
    let left = psql_scalar(&format!(
        "SELECT count(*) FROM task WHERE id IN ('{slow_task}', '{held_task}') AND conversation_id IS NULL AND result_content IS NULL \
         AND description = '[erased]' AND conversation_ref LIKE 'erased:%'"
    ))?;
    ensure!(
        left == "2",
        "the conversation's task rows are erased in place: {left} of 2"
    );
    // The same ref starts from nothing: the first message of the new history is this one.
    ensure!(
        stage.say(&conv, "RECALL")? == "RECALL",
        "a deleted conversation starts fresh"
    );
    ensure!(
        stage.adapter().unsolicited()?.len() == after,
        "the cancelled run delivered nothing"
    );
    Ok(())
}

// ---------- journey 3 ----------
//
// The admin API changes what one live conversation may do, between two of its messages: RBAC (a binding removed and restored), the
// usage budget, the approval gate (an operator denial) and the user's status. Each change is read by the very next turn, and when
// it is undone the conversation carries on with its history intact.
#[test]
fn the_operator_steps_in_between_the_messages_of_a_live_conversation() -> Result<()> {
    let stage = Stage::open(
        "journey-operator",
        "journey-supervised",
        Cast {
            gated: true,
            ..Cast::default()
        },
    )?;
    let conv = unique("jr-operator");
    let user = stage.user;
    let hw = audit_high_water()?;

    let opening = format!("first day at work {}", unique("jr"));
    ensure!(stage.say(&conv, &opening)? == format!("echo: {opening}"));
    ensure!(
        stage
            .say(&conv, &fetch("http_get", "jr-allowed-1"))?
            .contains("jr-allowed-1"),
        "the granted tool runs"
    );

    // 1. The operator removes the user's binding to the role that grants http_get: the next call is refused, no Job runs.
    let role = psql_scalar(&format!(
        "SELECT r.name FROM role r JOIN role_permission p ON p.role_id = r.id JOIN role_binding b ON b.role_id = r.id \
         WHERE p.resource = 'tool:http_get' AND b.subject_kind = 'user' AND b.subject_id = (SELECT id::text FROM \"user\" WHERE username = '{user}')"
    ))?;
    ensure!(
        role.starts_with("e2e-fixture-tool:http_get-"),
        "the fixture's http_get role: {role:?}"
    );
    stage.op_ok(
        &[
            "binding",
            "delete",
            "--role",
            &role,
            "--subject-kind",
            "user",
            "--subject",
            user,
        ],
        None,
    )?;
    let jobs_before = job_names()?;
    let denied = stage.refused(&conv, &fetch("http_get", "jr-revoked-2"))?;
    ensure!(
        denied.contains("unknown tool http_get") && !denied.contains("jr-revoked-2"),
        "the model is told the tool is not there: {denied:?}"
    );
    ensure!(
        psql_scalar(&format!("SELECT count(*) > 0 FROM authz_audit WHERE id > {hw} AND resource = 'tool:http_get' AND verdict = 'deny'"))? == "t",
        "the refusal is audited"
    );
    let new_jobs: Vec<_> = job_names()?
        .into_iter()
        .filter(|j| !jobs_before.contains(j))
        .collect();
    ensure!(
        new_jobs.is_empty(),
        "a revoked tool created Job(s): {new_jobs:?}"
    );
    // Restored, the same request works.
    stage.op_ok(
        &[
            "binding",
            "create",
            "--role",
            &role,
            "--subject-kind",
            "user",
            "--subject",
            user,
        ],
        None,
    )?;
    ensure!(
        stage
            .say(&conv, &fetch("http_get", "jr-restored-3"))?
            .contains("jr-restored-3"),
        "the restored grant works"
    );

    // 2. A 1-token daily budget: the spend so far already exceeds it, so the next message is refused; removed, chat resumes.
    stage.op_ok(
        &[
            "usage", "budget", "set", "--user", user, "--metric", "tokens", "--period", "day",
            "--max", "1",
        ],
        None,
    )?;
    let over = stage.refused(&conv, "one more question")?;
    ensure!(
        over.contains(&format!(
            "usage budget reached (user {user}, day); resets at "
        )),
        "the budget refusal: {over:?}"
    );
    stage.op_ok(
        &[
            "usage", "budget", "remove", "--user", user, "--metric", "tokens", "--period", "day",
        ],
        None,
    )?;
    ensure!(stage.say(&conv, "one more question")? == "echo: one more question");

    // 3. The model asks for a gated tool; the operator finds the pending approval and denies it; the model is told.
    let h = stage.say_bg(&conv, &fetch(GATED, "jr-gated-4"));
    let id = wait_until(
        "the pending approval in the operator's list",
        BUDGET,
        Duration::from_millis(500),
        || {
            let listed = stage.op(&["approval", "list", "--user", user, "--status", "pending"])?;
            Ok(items(&listed)?
                .first()
                .and_then(|a| a["id"].as_str().map(str::to_string)))
        },
        || "no pending approval".to_string(),
    )?;
    let denied = stage.op(&["approval", "deny", &id])?;
    ensure!(
        denied["status"] == "denied" && denied["resolution"] == "admin",
        "approval deny: {denied}"
    );
    let out = join(h)?;
    ensure!(
        out.contains("An operator declined this tool call."),
        "the model is told who declined: {out:?}"
    );
    ensure!(
        approval_audit(hw, "operator_denied", "deny")? == "1",
        "one operator_denied audit row"
    );

    // 4. The user is disabled mid-conversation, then enabled: refused, then answered with the history it had.
    stage.op_ok(&["user", "disable", user], None)?;
    let locked = stage.refused(&conv, "hello?")?;
    ensure!(
        locked.contains("not permitted") && !locked.contains("echo:"),
        "a disabled user's message: {locked:?}"
    );
    stage.op_ok(&["user", "enable", user], None)?;
    ensure!(
        stage.say(&conv, "RECALL")? == opening,
        "the conversation carries on from its history"
    );

    // The operator's record of the day.
    let audit = stage.op_ok(
        &["audit", "authz", "--user", user, "--verdict", "deny"],
        None,
    )?;
    ensure!(
        audit.contains("tool:http_get"),
        "the audit shows the refused tool call: {audit}"
    );
    ensure!(
        audit.contains(&format!("approval:{GATED}")),
        "the audit shows the operator's denial: {audit}"
    );
    Ok(())
}

// ---------- journey 4 ----------
//
// Faults in the model (a 429, a 500), in a tool (an upstream error), from the user (a cancel) and in the platform (the coordinator
// Pod is replaced) hit one conversation in turn. After each, the next message is answered and the model is still sent the thread
// from its first message.
#[test]
fn faults_do_not_poison_a_conversation() -> Result<()> {
    let mut stage = Stage::open(
        "journey-faults",
        "journey-unlucky",
        Cast {
            tool_events: true,
            ..Cast::default()
        },
    )?;
    let conv = unique("jr-faults");
    let opening = format!("this will be a rough day {}", unique("jr"));
    ensure!(stage.say(&conv, &opening)? == format!("echo: {opening}"));
    let intact = |stage: &Stage, after: &str| -> Result<()> {
        let recalled = stage.say(&conv, "RECALL")?;
        ensure!(
            recalled == opening,
            "after {after}, RECALL returned {recalled:?}"
        );
        Ok(())
    };

    // 1. The provider is overloaded once: the coordinator retries through the broker and the user sees a normal reply.
    let flaky = format!("RETRY_ONCE_429 {}", unique("jr"));
    ensure!(
        stage.say(&conv, &flaky)? == format!("echo: {flaky}"),
        "the retried call answers"
    );
    intact(&stage, "a 429")?;

    // 2. The provider fails outright: the user is told the turn failed, without the provider's status or address.
    let failed = stage.refused(&conv, "FAIL_STATUS:500 the model is down")?;
    ensure!(
        failed.contains("turn_error"),
        "a failed model call ends the turn in an error: {failed:?}"
    );
    ensure!(
        !failed.contains("fake-llm")
            && !failed.contains("svc.cluster.local")
            && !failed.contains("500"),
        "the error names no upstream: {failed:?}"
    );
    intact(&stage, "a failed model call")?;

    // 3. A tool's upstream fails: the turn completes, the model sees the failure and the adapter gets a typed notice.
    let done = stage.done(&conv, "CALL_TOOL:http_get:{\"path\":\"/status/500\"}")?;
    ensure!(
        done["text"]
            .as_str()
            .unwrap_or_default()
            .starts_with("tool result received:"),
        "{done}"
    );
    ensure!(
        done["tool_failures"]
            == json!([{"tool": "http_get", "code": "tool_error", "message": "the tool reported an error"}]),
        "tool_failures: {done}"
    );
    ensure!(
        stage
            .say(&conv, &fetch("http_get", "jr-works-1"))?
            .contains("jr-works-1"),
        "the same tool works on the next call"
    );
    intact(&stage, "a failed tool")?;

    // 4. The user cancels a turn the model is slow to answer.
    let h = stage.say_bg(&conv, "DELAY_MS:60000 think hard");
    wait_until(
        "the slow turn to be running",
        BUDGET,
        Duration::from_millis(300),
        || {
            let n = psql_scalar(&format!(
                "SELECT count(*) FROM turn WHERE channel_instance_id = '{}' AND conversation_ref = '{conv}' AND state = 'running'",
                stage.instance
            ))?;
            Ok((n == "1").then_some(()))
        },
        || "no running turn".to_string(),
    )?;
    let ack = stage.adapter().cancel(NATIVE_USER, &conv)?;
    ensure!(
        ack["cancelled"] == true,
        "the cancel is acknowledged: {ack}"
    );
    let text = join(h)?;
    ensure!(
        text.contains("turn_cancelled"),
        "the cancelled turn's stream: {text}"
    );
    intact(&stage, "a cancelled turn")?;

    // 5. The coordinator Pod is replaced. The adapter reconnects and the conversation is where the user left it.
    let (_, before) = stage.history(&conv)?;
    restart_deployment_and_wait_stable("coordinator", "app=coordinator")?;
    stage.reconnect()?;
    let (status, after) = stage.history(&conv)?;
    ensure!(
        status == 200 && after == before,
        "the history survived the restart unchanged"
    );
    intact(&stage, "a coordinator restart")?;
    ensure!(
        stage
            .say(&conv, &fetch("http_get", "jr-works-2"))?
            .contains("jr-works-2"),
        "tools work on the new Pod"
    );
    Ok(())
}

// ---------- journey 5 ----------
//
// Audio in and audio out around an ordinary tool call: the adapter uploads a voice note to the blob store, the coordinator has it
// transcribed (catalog entry `stt`, fake-llm's /v1/audio/transcriptions, through the broker), the model answers from the transcript,
// calls a registry tool, then speaks (`kubeclaw/speak`, catalog entry `tts`) and the MP3 comes back as an attachment the adapter can
// download. Counts are before/after deltas of fake-llm's /debug/calls.
#[test]
fn a_voice_conversation_hears_a_note_uses_a_tool_and_answers_aloud() -> Result<()> {
    use sha2::{Digest, Sha256};
    const WAV: &[u8] = b"RIFF\0\0\0\0WAVEfmt journey";
    let stage = Stage::open(
        "journey-voice",
        "journey-speaker",
        Cast {
            voice: true,
            ..Cast::default()
        },
    )?;
    let conv = unique("jr-voice");
    let fake_llm = PortForward::start("fake-llm", 8080)?;
    let calls_on = |path: &str| -> Result<usize> {
        Ok(fake_llm_call_list(fake_llm.local_port)?
            .iter()
            .filter(|c| c["path"] == path)
            .count())
    };
    let (stt0, tts0) = (
        calls_on("/v1/audio/transcriptions")?,
        calls_on("/v1/audio/speech")?,
    );

    let opening = format!("I will send you a voice note {}", unique("jr"));
    ensure!(stage.say(&conv, &opening)? == format!("echo: {opening}"));

    // 1. The voice note: the model is given its transcript, not the bytes. The transcript is its own user row in front of the
    // user's message (the user's words stay last), which the plain echo does not repeat, so the message asks for the trailing rows.
    let transcript = format!("fake transcript of {} bytes", WAV.len());
    let heard = stage.done_with(&conv, "SHOW_TRAILING_USER", "audio/wav", WAV)?;
    ensure!(
        heard["text"]
            .as_str()
            .is_some_and(|t| t.contains(&transcript)),
        "the model saw the transcript: {heard}"
    );

    // 2. An ordinary tool call in the same thread.
    ensure!(
        stage
            .say(&conv, &fetch("http_get", "jr-spoken-1"))?
            .contains("jr-spoken-1"),
        "the tool runs between the two audio steps"
    );

    // 3. The model answers aloud: the reply carries an MP3 the adapter can fetch from the blob listener.
    let spoken = stage.done(
        &conv,
        &format!(
            "CALL_TOOL:kubeclaw/speak:{}",
            json!({"text": "here is what I found"})
        ),
    )?;
    let atts = spoken["attachments"]
        .as_array()
        .with_context(|| format!("no attachments in {spoken}"))?;
    ensure!(
        atts.len() == 1 && atts[0]["mime"] == "audio/mpeg",
        "one MP3 attachment: {spoken}"
    );
    let sha = atts[0]["sha256"].as_str().context("attachment sha256")?;
    let blob = PortForward::start("coordinator", 9001)?;
    let fetched = reqwest::blocking::Client::new()
        .get(format!(
            "http://127.0.0.1:{}/v1/blobs/{sha}",
            blob.local_port
        ))
        .header("x-kubeclaw-instance", stage.instance)
        .header("authorization", format!("Bearer {}", stage.credential))
        .timeout(Duration::from_secs(30))
        .send()
        .context("GET /v1/blobs")?;
    ensure!(
        fetched.status() == 200,
        "blob fetch: HTTP {}",
        fetched.status()
    );
    let mp3 = fetched.bytes()?;
    ensure!(
        mp3.starts_with(b"ID3") && format!("{:x}", Sha256::digest(&mp3)) == sha,
        "the delivered bytes are the synthesized MP3 ({} bytes)",
        mp3.len()
    );

    // 4. Later in the thread the model can read the note's transcript back by handle, without a new transcription.
    let handle = format!("att_{}", &format!("{:x}", Sha256::digest(WAV))[..12]);
    let read = stage.say(
        &conv,
        &format!(
            "CALL_TOOL:kubeclaw/read_attachment:{}",
            json!({"handle": handle, "text": true})
        ),
    )?;
    ensure!(
        read.contains(&transcript),
        "the stored transcript is read back: {read}"
    );
    ensure!(
        calls_on("/v1/audio/transcriptions")? - stt0 == 1,
        "exactly one transcription request for the whole conversation"
    );
    ensure!(
        calls_on("/v1/audio/speech")? - tts0 == 1,
        "exactly one speech request"
    );
    ensure!(
        stage.say(&conv, "RECALL")? == opening,
        "RECALL returns the opening message"
    );

    // The user's history keeps the voice note as an attachment. (The spoken reply is delivered with its turn only: `History` returns
    // attachments of stored `kubeclaw_attachment` blocks, and a tool's user-facing file is not stored as one, so nothing is asserted
    // about the assistant side here.)
    let (status, messages) = stage.history(&conv)?;
    ensure!(status == 200, "GET /history: HTTP {status}");
    let sent: Vec<String> = messages
        .iter()
        .filter(|m| m["role"] == "user")
        .flat_map(|m| m["attachments"].as_array().cloned().unwrap_or_default())
        .filter_map(|a| a["mime"].as_str().map(str::to_string))
        .collect();
    ensure!(
        sent == ["audio/wav"],
        "history attachments of the user: {sent:?}"
    );
    Ok(())
}

// ---------- journey 6 ----------
//
// A capability as an actor of its own. The model calls `echo__slow_task`; capability-echo reports a background task and the turn
// ends. The test then plays the capability's worker with its service token, through the broker's `kubeclaw-gateway` route (the only
// way a workload reaches the coordinator): it asks for a task delegation, makes an LLM call with it (charged to the user, audited as
// the capability acting for the task), posts a progress note the model can list, and completes the task, whose result arrives in the
// conversation as an unsolicited turn. The user chats throughout.
#[test]
fn a_capability_works_in_the_background_for_a_user_who_keeps_chatting() -> Result<()> {
    let stage = Stage::open(
        "journey-capability",
        "journey-delegator",
        Cast {
            echo: true,
            tasks: true,
            ..Cast::default()
        },
    )?;
    let conv = unique("jr-capability");
    let ext = unique("jr-ext");
    let service_token = mint_service_token(&stage.admin, "echo")?;
    let broker = PortForward::start("broker", 8443)?;
    let fake_llm = PortForward::start("fake-llm", 8080)?;
    let gateway = |path: &str, token: &str, body: Value| {
        gateway_post_via_broker(broker.local_port, path, token, &body)
    };
    let chat_calls = || -> Result<usize> {
        Ok(fake_llm_call_list(fake_llm.local_port)?
            .iter()
            .filter(|c| c["path"] == "/v1/chat/completions")
            .count())
    };
    let task = |column: &str| {
        psql_scalar(&format!(
            "SELECT {column} FROM task WHERE capability = 'echo' AND external_id = '{ext}'"
        ))
    };
    let user_id = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{}'",
        stage.user
    ))?;

    let opening = format!("please audit my project {}", unique("jr"));
    ensure!(stage.say(&conv, &opening)? == format!("echo: {opening}"));

    // 1. The model hands the work to the capability; the turn ends with a handle, not a result.
    let started = stage.say(
        &conv,
        &format!(
            "CALL_TOOL:echo__slow_task:{}",
            json!({"external_id": ext, "deadline_seconds": 600, "description": "project audit"})
        ),
    )?;
    let id = task("id")?;
    ensure!(
        !id.is_empty() && started.contains(&format!("task {id} started: project audit")),
        "the model saw the task handle: {started}"
    );
    let seen = stage.adapter().unsolicited()?.len();

    // 2. The capability works on its own: an LLM call under the task's delegation, then a progress note.
    let (status, body) = gateway(
        &format!("/v1/tasks/{ext}/delegation"),
        &service_token,
        json!({}),
    )?;
    ensure!(status == 200, "delegation: HTTP {status} {body}");
    let delegation = serde_json::from_str::<Value>(&body)?["delegation"]
        .as_str()
        .context("no delegation token")?
        .to_string();
    let before = chat_calls()?;
    let (status, body) = gateway(
        "/v1/chat/completions",
        &delegation,
        json!({"model": "fake-chat-1", "max_completion_tokens": 64,
               "messages": [{"role": "user", "content": "summarise the audit so far"}]}),
    )?;
    ensure!(
        status == 200,
        "the delegated LLM call: HTTP {status} {body}"
    );
    ensure!(
        chat_calls()? == before + 1,
        "the model provider saw the capability's call"
    );
    ensure!(
        psql_scalar(&format!(
            "SELECT count(*) FROM authz_audit WHERE resource = 'task:{id}' AND principal = '{user_id}' AND via = 'capability:echo' \
             AND reason LIKE 'task-mode call to llm:chat%'"
        ))? == "1",
        "the call is audited as the capability acting for the user's task"
    );
    let (status, body) = gateway(
        &format!("/v1/tasks/{ext}/progress"),
        &service_token,
        json!({"note": "audited 3 of 12 modules"}),
    )?;
    ensure!(status == 200, "progress: HTTP {status} {body}");

    // 3. Meanwhile the user chats, and the model can report on the task.
    ensure!(stage.say(&conv, "how is it going?")? == "echo: how is it going?");
    let listed = stage.say(&conv, "CALL_TOOL:kubeclaw/list_tasks:{}")?;
    ensure!(
        listed.contains(&id) && listed.contains("audited 3 of 12 modules"),
        "list_tasks shows the task and its note: {listed}"
    );
    ensure!(
        task("status")? == "running",
        "still running: {:?}",
        task("status")
    );

    // 4. The capability finishes; the result reaches the user unasked, framed as tool output.
    let (status, body) = gateway(
        &format!("/v1/tasks/{ext}/complete"),
        &service_token,
        json!({"content": [{"type": "text", "text": "audit found 2 issues"}], "isError": false}),
    )?;
    ensure!(status == 202, "complete: HTTP {status} {body}");
    let report = stage.wait_unsolicited("the task's follow-up turn", seen, |t| {
        t.contains("audit found 2 issues")
    })?;
    ensure!(
        report.contains(&format!(
            "[background task {id} from capability echo finished: completed;"
        )),
        "{report}"
    );
    ensure!(
        task("status || '/' || delivery_status")? == "completed/delivered",
        "{:?}",
        task("status || '/' || delivery_status")
    );
    // A token of the finished task is dead, and a second completion changes nothing.
    let (status, _) = gateway(
        "/v1/chat/completions",
        &delegation,
        json!({"model": "fake-chat-1", "max_completion_tokens": 64,
               "messages": [{"role": "user", "content": "late"}]}),
    )?;
    ensure!(
        status == 401,
        "a finished task's delegation is refused: HTTP {status}"
    );
    ensure!(
        stage.adapter().unsolicited()?.len() == seen + 1,
        "exactly one follow-up"
    );

    // 5. The thread is intact and the operator sees the task under the user.
    ensure!(
        stage.say(&conv, "RECALL")? == opening,
        "RECALL returns the opening message"
    );
    let tasks = stage.op(&["task", "list", "--user", stage.user])?;
    ensure!(
        items(&tasks)?
            .iter()
            .any(|t| t["id"] == id.as_str() && t["status"] == "completed"),
        "task list: {tasks}"
    );
    Ok(())
}
