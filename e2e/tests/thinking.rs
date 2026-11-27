// e2e/tests/thinking.rs
//
// Opt-in model thinking and thinking frames (docs/specs/2026-11-27-v2-thinking.md), through the real `reference/channel-http` vehicle and
// fake-llm. The deployment switch `KUBECLAW_THINKING_BUDGET_TOKENS` is NOT in the shared overlay: this file sets it on the coordinator
// (below the overlay's `KUBECLAW_MAX_OUTPUT_TOKENS=3000`) with `kubectl set env` plus a restart, and puts the original value back
// afterwards, pass or fail (the guard's Drop), the same per-file pattern as small_interface_items.rs.
//
// fake-llm scripts the model: `THINK:<text>|<rest>` puts a signed `thinking` block before the reply `<rest>` scripts (only when the
// request carries `thinking`), `REDACTED_THINK|<rest>` a redacted one, and a thinking tool loop whose assistant message does not start
// with the unmodified block is rejected with a 400 (so a tool turn completing proves the block was stored and passed back).
//
// Subagent thinking (docs/specs/2026-11-27-v2-subagent-thinking.md) rides the same budget: (g) an agent profile with no `thinking_budget_tokens`
// (inherit) runs a `THINK:<text>|CALL_TOOL:http_get:...` task and the run's report carries fake-llm's "(thinking passed back)" marker (the run
// requested thinking and the stored block came back verified), (h) a profile with `thinking_budget_tokens: 0` runs the same task and yields the
// plain tool reply (the positive control); neither shows a thinking frame or the thinking text anywhere on the channel, in History or in the
// stored messages. The profiles are created through the admin API and deleted afterwards.
//
// One test function runs the scenarios in sequence so the coordinator restarts twice in total, not twice per scenario:
// (a) an `adapter_attested` instance (type `http-attested`) with `output.thinking_max = stream`, a channel-http declaring `stream` and
// a DIRECT conversation receives `thinking` SSE events for a `THINK:` turn (and one redacted frame for `REDACTED_THINK|`), none of the
// text in the reply or in History; (b) the group clamp is integration-pinned only (the e2e deployment refuses group turns before the model); (c) an adapter declaring nothing gets none; (d) an unverified
// instance gets none; (e) a `THINK:` + tool-call turn completes and its reply arrives (frames for model call 1 only), History without
// thinking text; (f) an instance whose `output` sets no `thinking_max` (the default `none`) gets none though it declared `stream`; (g), (h) as above.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` built from this branch and `--test-threads=1`.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "think-user";
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "thinking-admin";
const ADMIN_PW: &str = "thinking-admin-pw-1";
const ATTESTED_TYPE: &str = "http-attested";
const BUDGET_ENV: &str = "KUBECLAW_THINKING_BUDGET_TOKENS";
const BUDGET: &str = "1024";
/// fake-llm's positive control: the follow-up answer when it verified the thinking block of the assistant message it was given.
const PASSED_BACK: &str = "tool result received (thinking passed back):";
const PROFILE_INHERIT: &str = "think_inherit";
const PROFILE_OFF: &str = "think_off";
const SUB_THOUGHT: &str = "subagent plans the fetch";
const SUB_TASK: &str = "THINK:subagent plans the fetch|CALL_TOOL:http_get:{\"path\":\"/get?m=sub-think-7301\"}";
const THINK_CALL: &str = "THINK:plan the http call|CALL_TOOL:http_get:{\"path\":\"/get\"}";

/// The value of an env var on the live coordinator Deployment ("" when absent).
fn live_env(name: &str) -> Result<String> {
    kubectl(&[
        "-n", NAMESPACE, "get", "deployment/coordinator", "-o",
        &format!("jsonpath={{.spec.template.spec.containers[0].env[?(@.name==\"{name}\")].value}}"),
    ])
    .map(|s| s.trim().to_string())
}

/// Brings the coordinator's thinking budget to `want` (`None` = unset), restarting only when it differs. Called BEFORE any port-forward
/// to the coordinator is opened.
fn ensure_coordinator_env(want: Option<&str>) -> Result<()> {
    let live = live_env(BUDGET_ENV)?;
    let change = match want {
        Some(v) if live != v => format!("{BUDGET_ENV}={v}"),
        None if !live.is_empty() => format!("{BUDGET_ENV}-"),
        _ => return Ok(()),
    };
    kubectl(&["-n", NAMESPACE, "set", "env", "deployment/coordinator", &change]).context("kubectl set env on the coordinator")?;
    restart_deployment_and_wait_stable("coordinator", "app=coordinator")
}

/// Puts the coordinator's thinking budget back to what it was when the test started, whatever happens.
struct RestoreBudget {
    original: Option<String>,
}
impl Drop for RestoreBudget {
    fn drop(&mut self) {
        if let Err(e) = ensure_coordinator_env(self.original.as_deref()) {
            eprintln!("thinking: FAILED to restore {BUDGET_ENV} ({:?}); later tests will misbehave: {e:#}", self.original);
        }
    }
}

/// Deletes the profiles this test creates, pass or fail (runs go with their conversation).
struct ProfileCleanup;
impl ProfileCleanup {
    fn sweep() {
        let sql = format!("DELETE FROM agent_profile WHERE name IN ('{PROFILE_INHERIT}', '{PROFILE_OFF}')");
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("thinking profile cleanup failed ({sql}): {e:#}");
        }
    }
}
impl Drop for ProfileCleanup {
    fn drop(&mut self) {
        ProfileCleanup::sweep();
    }
}

/// Creates a profile through the admin API; `budget` is the `thinking_budget_tokens` value (`None` leaves the field out = inherit).
fn put_profile(admin: &AdminSession, name: &str, budget: Option<u32>) -> Result<()> {
    let mut body = json!({
        "description": format!("e2e subagent thinking profile {name}"),
        "system_prompt": "Complete the task you are given, then reply with a concise report.",
        "tools": ["http_get"],
        "modes": "both",
    });
    if let Some(b) = budget {
        body["thinking_budget_tokens"] = json!(b);
    }
    let file = std::env::temp_dir().join(format!("{name}-{}.json", std::process::id()));
    std::fs::write(&file, body.to_string()).context("writing the profile file")?;
    let path = file.to_string_lossy().to_string();
    let out = admin.json(&["agent-profile", "put", name, "--file", &path]);
    let _ = std::fs::remove_file(&file);
    let stored = out?;
    ensure!(stored["name"] == name, "stored profile: {stored}");
    Ok(())
}

struct Env {
    adapter: ChannelHttpProcess,
    instance: String,
    _admin: AdminSession,
    _coord_pf: PortForward,
}

impl Drop for Env {
    fn drop(&mut self) {
        for sql in [
            format!("UPDATE channel_instance SET output = '{{}}'::jsonb WHERE id = '{}'", self.instance),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{}'", self.instance),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("thinking cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Env {
    /// A fresh instance (`attested` = type `http-attested`, verification adapter_attested; else the default `http`, verification
    /// none) with the operator `output` applied through the admin API, and a channel-http that declares thinking `stream` when
    /// `declare` (else nothing).
    fn start(instance: &str, attested: bool, output: Option<Value>, declare: bool) -> Result<Env> {
        Env::start_with_grants(instance, attested, output, declare, &[])
    }

    /// `start` with extra RBAC grants for the seeded user.
    fn start_with_grants(instance: &str, attested: bool, output: Option<Value>, declare: bool, grants: &[&str]) -> Result<Env> {
        let channel_type = if attested { ATTESTED_TYPE } else { "http" };
        let mut extra = vec!["--grant-tool", "http_get", "--register-tool", "http_get:tool-http-get:e2e:echo-passthrough"];
        if attested {
            extra.extend(["--verification", "adapter_attested"]);
        }
        let credential = seed_e2e_fixture_with_capability_and_type(instance, channel_type, USER, grants, &[], &extra)?;
        let credential_file = write_temp_credential(&format!("thinking-{instance}"), &credential);
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        if let Some(output) = output {
            set_output(&admin, instance, Some(output))?;
        }
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let mut env: Vec<(&str, &str)> = vec![("KUBECLAW_CHANNEL_TYPE", channel_type)];
        if declare {
            env.push(("KUBECLAW_CHANNEL_DECLARE_THINKING", "stream"));
        }
        let adapter = ChannelHttpProcess::start_with_env(
            &binary,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            instance,
            &credential_file,
            &env,
        )?;
        Ok(Env { adapter, instance: instance.to_string(), _admin: admin, _coord_pf: coord_pf })
    }

    /// One turn: the conversation ref used plus the whole SSE stream as `(event name, data)`.
    fn turn(&self, text: &str, kind: Option<&str>) -> Result<(String, Vec<(Option<String>, Value)>)> {
        let conv = unique("th-conv");
        let mut body = json!({
            "user": NATIVE_USER, "conversation": conv, "text": text, "idempotency_key": unique("th-key"),
        });
        if let Some(kind) = kind {
            body["kind"] = json!(kind);
        }
        let resp = reqwest::blocking::Client::new()
            .post(format!("http://{}/message", self.adapter.http_addr))
            .json(&body)
            .timeout(Duration::from_secs(120))
            .send()
            .context("POST /message")?;
        let status = resp.status();
        let raw = resp.text().context("reading the SSE body")?;
        ensure!(status.is_success(), "POST /message returned {status}: {raw}");
        Ok((conv, parse_named(&raw)))
    }

    /// The adapter's `GET /history` texts for `conv`, oldest first, as `(role, text)`.
    fn history(&self, conv: &str) -> Result<Vec<(String, String)>> {
        let resp = reqwest::blocking::Client::new()
            .get(format!("http://{}/history", self.adapter.http_addr))
            .query(&[("conversation", conv)])
            .timeout(Duration::from_secs(30))
            .send()
            .context("GET /history")?;
        ensure!(resp.status().is_success(), "GET /history returned {}", resp.status());
        let body: Value = resp.json().context("GET /history was not JSON")?;
        Ok(body["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|m| (m["role"].as_str().unwrap_or_default().to_string(), m["text"].as_str().unwrap_or_default().to_string()))
            .collect())
    }
}

/// Fails fast, with the fix, when the cluster predates this branch: a fake-llm that understands `THINK:`. Checked before the
/// coordinator is touched.
fn preconditions() -> Result<()> {
    let pf = PortForward::start("fake-llm", 8080)?;
    let body: Value = reqwest::blocking::Client::new()
        .post(format!("http://127.0.0.1:{}/v1/messages", pf.local_port))
        .json(&json!({"model": "probe", "max_tokens": 16, "thinking": {"type": "enabled", "budget_tokens": 1024},
                      "messages": [{"role": "user", "content": "THINK:probe|hi"}]}))
        .timeout(Duration::from_secs(20))
        .send()
        .context("probing fake-llm")?
        .json()
        .context("fake-llm probe answer was not JSON")?;
    let kinds: Vec<&str> = body["content"].as_array().map(|a| a.iter().filter_map(|b| b["type"].as_str()).collect()).unwrap_or_default();
    ensure!(
        kinds == ["thinking", "text"],
        "PRECONDITION: fake-llm does not understand THINK: (answered {body}); rebuild images and refresh: `bash e2e/build-images.sh` then `e2e/cluster-refresh.sh`"
    );
    Ok(())
}

/// GETs the instance, sets (`None` removes) `output`, PUTs it back (PUT is a full replace).
fn set_output(admin: &AdminSession, instance: &str, output: Option<Value>) -> Result<()> {
    let mut body = admin.json(&["channel-instance", "get", instance])?;
    let obj = body.as_object_mut().context("the instance is not an object")?;
    match output {
        Some(o) => {
            obj.insert("output".into(), o);
        }
        None => {
            obj.remove("output");
        }
    }
    let path = std::env::temp_dir().join(format!("{}.json", unique("thinking")));
    std::fs::write(&path, serde_json::to_vec(&body)?)?;
    let res = run_admin_cli(
        &admin.binary,
        &admin.addr,
        &["channel-instance", "put", "--file", path.to_str().unwrap(), "--token", &admin.token],
        None,
    );
    let _ = std::fs::remove_file(&path);
    let (ok, _, err) = res?;
    ensure!(ok, "channel-instance put {instance}: {err}");
    Ok(())
}

/// Every SSE event with its `event:` name (None for the default message event).
fn parse_named(body: &str) -> Vec<(Option<String>, Value)> {
    let mut out = Vec::new();
    for block in body.split("\n\n") {
        let (mut name, mut data) = (None, String::new());
        for line in block.lines() {
            if let Some(n) = line.strip_prefix("event:") {
                name = Some(n.trim().to_string());
            } else if let Some(d) = line.strip_prefix("data:") {
                data.push_str(d.trim_start());
            }
        }
        if let Ok(v) = serde_json::from_str::<Value>(&data) {
            out.push((name, v));
        }
    }
    // No silent drops: every `event:` block in the body parsed (the default message events have no name line).
    let named = body.split("\n\n").filter(|b| b.lines().any(|l| l.starts_with("event:"))).count();
    assert_eq!(out.iter().filter(|(n, _)| n.is_some()).count(), named, "an SSE event block did not parse: {body}");
    out
}

fn done(events: &[(Option<String>, Value)]) -> Result<&Value> {
    events
        .iter()
        .map(|(_, v)| v)
        .rfind(|v| v.get("done") == Some(&json!(true)))
        .with_context(|| format!("no done event in {events:?}"))
}

fn done_text(events: &[(Option<String>, Value)]) -> Result<String> {
    Ok(done(events)?["text"].as_str().unwrap_or_default().to_string())
}

fn thinking(events: &[(Option<String>, Value)]) -> Vec<&Value> {
    events.iter().filter(|(n, _)| n.as_deref() == Some("thinking")).map(|(_, v)| v).collect()
}

fn thinking_text(frames: &[&Value], model_call: u64) -> String {
    frames.iter().filter(|f| f["model_call"] == json!(model_call)).filter_map(|f| f["text"].as_str()).collect()
}

/// Thinking text must be nowhere in the reply stream, the End or History (assistant rows and user rows alike).
fn assert_no_thinking_text_outside_frames(events: &[(Option<String>, Value)], history: &[(String, String)], needle: &str) {
    assert!(
        history.iter().any(|(role, t)| role == "assistant" && !t.is_empty()),
        "History has no assistant row to check (the check would pass vacuously): {history:?}"
    );
    for (name, v) in events {
        if name.as_deref() != Some("thinking") {
            assert!(!v.to_string().contains(needle), "thinking text in a non-thinking event {name:?}: {v}");
        }
    }
    assert!(
        !history.iter().any(|(role, t)| role == "assistant" && t.contains(needle)),
        "History carries thinking text: {history:?}"
    );
}

#[test]
fn thinking_frames_follow_the_operator_cap_the_declaration_and_the_clamps() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    preconditions()?;
    // Snapshot BEFORE the guard exists and before anything changes, then guard first so a failure below still restores.
    // A value equal to this test's own is a killed earlier run's leftover: restore to unset, not to it.
    let _restore = RestoreBudget { original: Some(live_env(BUDGET_ENV)?).filter(|v| !v.is_empty() && v != BUDGET) };
    ensure_coordinator_env(Some(BUDGET))?;
    let stream = || Some(json!({"thinking_max": "stream"}));

    // (a) attested + stream + declared + DIRECT: frames, never in the reply or History.
    {
        let env = Env::start("th-attested", true, stream(), true)?;
        let (conv, events) = env.turn("THINK:weighing the options carefully|hello", Some("direct"))?;
        assert_eq!(done_text(&events)?, "echo: hello", "{events:?}");
        let frames = thinking(&events);
        assert!(!frames.is_empty(), "thinking frames for a THINK: turn on an attested direct conversation: {events:?}");
        assert!(frames.iter().all(|f| f["model_call"] == json!(1) && f["redacted"] == json!(false)), "{frames:?}");
        assert_eq!(thinking_text(&frames, 1), "weighing the options carefully", "the deltas add up to the thinking text");
        let history = env.history(&conv)?;
        assert_no_thinking_text_outside_frames(&events, &history, "weighing the options");

        // a redacted block is one frame with no text
        let (_conv, events) = env.turn("REDACTED_THINK|hello", Some("direct"))?;
        let frames = thinking(&events);
        assert_eq!(frames.len(), 1, "one frame for the redacted block: {events:?}");
        assert_eq!(frames[0]["redacted"], json!(true));
        assert_eq!(frames[0]["text"], json!(""));
        assert_eq!(done_text(&events)?, "echo: hello");

        // (e) THINK: + a tool call: fake-llm answers 400 to the second request unless the stored block was passed back unchanged.
        let (conv, events) = env.turn(THINK_CALL, Some("direct"))?;
        assert!(
            done_text(&events)?.starts_with(PASSED_BACK),
            "the tool turn completes and fake-llm confirms the stored block came back verified: {events:?}"
        );
        let frames = thinking(&events);
        assert_eq!(thinking_text(&frames, 1), "plan the http call", "{events:?}");
        assert!(frames.iter().all(|f| f["model_call"] == json!(1)), "the second call (scripted without thinking) shows none: {frames:?}");
        let history = env.history(&conv)?;
        assert_no_thinking_text_outside_frames(&events, &history, "plan the http call");

        // (b) the group clamp is not asserted here: the e2e deployment refuses group conversations before any model call
        // (`group_tools_disabled`), so a group turn cannot show it; it is integration-pinned in
        // crates/coordinator/tests/channel_output_turn.rs (thinking_in_groups lifts only the group clamp).
    }

    // (c) the adapter declares nothing: the operator cap alone sends nothing.
    {
        let env = Env::start("th-undeclared", true, stream(), false)?;
        let (_conv, events) = env.turn("THINK:undeclared thoughts|hello", Some("direct"))?;
        assert!(thinking(&events).is_empty(), "an undeclared adapter gets none: {events:?}");
        assert_eq!(done_text(&events)?, "echo: hello");
        // Thinking is still generated (and stored and passed back) for the tool loop; only the frames are suppressed.
        let (_conv, events) = env.turn(THINK_CALL, Some("direct"))?;
        assert!(thinking(&events).is_empty(), "{events:?}");
        assert!(done_text(&events)?.starts_with(PASSED_BACK), "thinking was active while its frames were suppressed: {events:?}");
    }

    // (d) an unverified instance (verification none) never receives thinking.
    {
        let env = Env::start("th-unverified", false, stream(), true)?;
        let (_conv, events) = env.turn("THINK:unverified thoughts|hello", Some("direct"))?;
        assert!(thinking(&events).is_empty(), "an unverified instance gets none: {events:?}");
        assert_eq!(done_text(&events)?, "echo: hello");
    }

    // (f) the operator cap is `none` (the default): declared, but nothing is sent; the turn is unchanged.
    {
        let env = Env::start("th-capnone", true, None, true)?;
        let (_conv, events) = env.turn("THINK:capped thoughts|hello", Some("direct"))?;
        assert!(thinking(&events).is_empty(), "thinking_max none (default) sends none: {events:?}");
        assert_eq!(done_text(&events)?, "echo: hello");
    }

    // (g)/(h) subagent runs: the inherit profile requests thinking (the deployment budget, 1024, fits the 3000 output limit) and passes the
    // stored block back; the `0` profile does not. Never any thinking frame or text outside the run.
    {
        let _profiles = ProfileCleanup;
        ProfileCleanup::sweep();
        let env = Env::start_with_grants(
            "th-subagent",
            true,
            stream(),
            true,
            &["tool:kubeclaw/run_agent", "tool:http_get", "agent:think_inherit", "agent:think_off"],
        )?;
        put_profile(&env._admin, PROFILE_INHERIT, None)?;
        put_profile(&env._admin, PROFILE_OFF, Some(0))?;
        let run = |profile: &str| -> Result<(String, Vec<(Option<String>, Value)>)> {
            env.turn(&format!("CALL_TOOL:kubeclaw/run_agent:{}", json!({"profile": profile, "task": SUB_TASK})), Some("direct"))
        };
        let check_hidden = |conv: &str, events: &[(Option<String>, Value)]| -> Result<()> {
            assert!(thinking(events).is_empty(), "a subagent run's thinking is never shown: {events:?}");
            let history = env.history(conv)?;
            assert_no_thinking_text_outside_frames(events, &history, SUB_THOUGHT);
            let stored = psql_scalar(&format!(
                "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
                 WHERE c.channel_instance_id = '{}' AND c.conversation_ref = '{conv}' AND (m.content::text LIKE '%fakesig-%' OR m.content::text LIKE '%fake-redacted-data%')",
                env.instance
            ))?;
            // The task text itself is stored (the user message and the parent's tool_use input), so the check looks for fake-llm's
            // thinking signature / redacted data, which only a thinking block carries.
            assert_eq!(stored, "0", "no thinking block from the run is in the conversation's stored messages");
            Ok(())
        };

        // (g) inherit
        let (conv, events) = run(PROFILE_INHERIT)?;
        let reply = done_text(&events)?;
        assert!(reply.contains("[subagent run "), "the run's report reached the parent: {reply}");
        assert!(
            reply.contains("(thinking passed back)"),
            "an inheriting profile's run requested thinking and fake-llm verified the block passed back: {reply}"
        );
        check_hidden(&conv, &events)?;

        // (h) explicit 0: the same task yields the plain tool reply
        let (conv, events) = run(PROFILE_OFF)?;
        let reply = done_text(&events)?;
        assert!(reply.contains("[subagent run "), "the run's report reached the parent: {reply}");
        assert!(reply.contains("tool result received:"), "the run still used its tool: {reply}");
        assert!(!reply.contains("(thinking passed back)"), "thinking_budget_tokens 0 requests no thinking: {reply}");
        check_hidden(&conv, &events)?;
    }
    Ok(())
}
