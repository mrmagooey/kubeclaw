// e2e/tests/channel_output.rs
//
// Channel output (docs/specs/2026-11-27-v2-channel-output.md): the reply mode (`narrated` | `final` | `summary`) and the tool
// activity level (`status` | `detail`) an adapter declares at Register, capped by the operator's `output` on the channel
// instance (admin `PUT /admin/channel-instances/:id`), through the real `reference/channel-http` vehicle and fake-llm.
//
// The turn script uses `NARRATE_CALL_TOOL:<text>|http_get:{...}` (fake-llm): call 1 is the text and a tool call, call 2 (after the
// tool result) is `tool result received: ...`. So a turn has an interim text (`INTERIM`) and a final text, and the modes differ on
// exactly that. The reply summary call is answered by fake-llm with `summary: <first 40 chars of the final reply>`;
// `REPLY_SUMMARY_FAIL` in the user's message makes it fail (the fallback).
//
// Cases: (a) default instance + a non-declaring adapter: chunks plus the joined End (unchanged); (b) `final`: no chunks, End = the
// final text only, History omits the interim row; (c) `summary`: End = `summary: ...`, History shows it; (d) ceiling `summary` with
// a failing summary call: the fixed "unavailable" note (delivered and stored); (e) `status`: STARTED/FINISHED frames with the tool
// name and no arguments/results; (f) `detail` clamps to `status` on an unverified instance (the e2e channel-http fixtures are
// verification `none`), and on an `adapter_attested` instance (type `http-attested`, DIRECT conversations) it carries the arguments
// and result; (g) an adapter declaring nothing on a capped instance gets no frames.
//
// What is NOT asserted here (integration-pinned in crates/coordinator/tests/channel_output_*.rs): the group/covered-turn clamps of
// `detail`, the summary input rules, cancellation, History under several sessions, erase/retract clearing the summary.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` built from this branch (migration 0085) and `--test-threads=1`.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "co-user";
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "channel-output-admin";
const ADMIN_PW: &str = "channel-output-admin-pw-1";
const ATTESTED_TYPE: &str = "http-attested";
const INTERIM: &str = "let me check that";
const NARRATED_CALL: &str = "NARRATE_CALL_TOOL:let me check that|http_get:{\"path\":\"/get\"}";
const PLAIN_CALL: &str = "CALL_TOOL:http_get:{\"path\":\"/get\"}";
const UNAVAILABLE: &str = "(a summary of this reply is unavailable)";

struct Env {
    adapter: ChannelHttpProcess,
    instance: String,
    _admin: AdminSession,
    _coord_pf: PortForward,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Drop for Env {
    fn drop(&mut self) {
        // The instance row is re-created by the next seed, but leave nothing capped behind either way.
        for sql in [
            format!("UPDATE channel_instance SET output = '{{}}'::jsonb WHERE id = '{}'", self.instance),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{}'", self.instance),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("channel_output cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Env {
    /// A fresh instance (`attested` = type `http-attested`, verification adapter_attested; else the default `http`, verification
    /// none) with the operator `output` applied through the admin API, and a channel-http that declares `reply` / `activity`
    /// (`""` = declares nothing).
    fn start(instance: &str, attested: bool, output: Option<Value>, reply: &str, activity: &str) -> Result<Env> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        ensure_control_plane()?;
        let _ring = shared_ring();
        preconditions()?;
        let channel_type = if attested { ATTESTED_TYPE } else { "http" };
        let mut extra = vec![
            "--grant-tool",
            "http_get",
            "--register-tool",
            "http_get:tool-http-get:e2e:echo-passthrough",
        ];
        if attested {
            extra.extend(["--verification", "adapter_attested"]);
        }
        let credential = seed_e2e_fixture_with_capability_and_type(instance, channel_type, USER, &[], &[], &extra)?;
        let credential_file = write_temp_credential(&format!("channel-output-{instance}"), &credential);
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        // An error before the Env exists leaves only a row the next seed replaces (and its `output` is re-set then).
        if let Some(output) = output {
            set_output(&admin, instance, Some(output))?;
        }
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let mut env: Vec<(&str, &str)> = vec![("KUBECLAW_CHANNEL_TYPE", channel_type)];
        if !reply.is_empty() {
            env.push(("KUBECLAW_CHANNEL_DECLARE_REPLY_MODE", reply));
        }
        if !activity.is_empty() {
            env.push(("KUBECLAW_CHANNEL_DECLARE_TOOL_ACTIVITY", activity));
        }
        let adapter = ChannelHttpProcess::start_with_env(
            &binary,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            instance,
            &credential_file,
            &env,
        )?;
        Ok(Env { adapter, instance: instance.to_string(), _admin: admin, _coord_pf: coord_pf, _serial: serial })
    }

    /// One turn: the whole SSE stream as `(event name, data)` plus the conversation ref used.
    fn turn(&self, text: &str, kind: Option<&str>) -> Result<(String, Vec<(Option<String>, Value)>)> {
        let conv = unique("co-conv");
        let mut body = json!({
            "user": NATIVE_USER, "conversation": conv, "text": text, "idempotency_key": unique("co-key"),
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

/// Fails fast, with the fix, when the cluster predates this branch: migration 0085 (`channel_instance.output`) and a fake-llm that
/// understands `NARRATE_CALL_TOOL`. Checked once per test binary.
fn preconditions() -> Result<()> {
    static CHECK: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    let r = CHECK.get_or_init(|| {
        let check = || -> Result<()> {
            let n = psql_scalar(
                "SELECT count(*) FROM information_schema.columns WHERE table_name = 'channel_instance' AND column_name = 'output'",
            )?;
            ensure!(n.trim() == "1", "migration 0085 is not applied (channel_instance.output is missing)");
            let pf = PortForward::start("fake-llm", 8080)?;
            let body: Value = reqwest::blocking::Client::new()
                .post(format!("http://127.0.0.1:{}/v1/messages", pf.local_port))
                .json(&json!({"model": "probe", "max_tokens": 16, "messages": [{"role": "user", "content": "NARRATE_CALL_TOOL:probe|t:{}"}]}))
                .timeout(Duration::from_secs(20))
                .send()
                .context("probing fake-llm")?
                .json()
                .context("fake-llm probe answer was not JSON")?;
            let kinds: Vec<&str> = body["content"].as_array().map(|a| a.iter().filter_map(|b| b["type"].as_str()).collect()).unwrap_or_default();
            ensure!(kinds == ["text", "tool_use"], "fake-llm does not understand NARRATE_CALL_TOOL (answered {body})");
            Ok(())
        };
        check().map_err(|e| format!("{e:#}"))
    });
    ensure!(
        r.is_ok(),
        "PRECONDITION: the cluster predates channel output: {}; rebuild images and refresh: `bash e2e/build-images.sh` then `e2e/cluster-refresh.sh`",
        r.as_ref().err().cloned().unwrap_or_default()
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
    let path = std::env::temp_dir().join(format!("{}.json", unique("channel-output")));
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
    out
}

fn done(events: &[(Option<String>, Value)]) -> Result<&Value> {
    events
        .iter()
        .map(|(_, v)| v)
        .rfind(|v| v.get("done") == Some(&json!(true)))
        .with_context(|| format!("no done event in {events:?}"))
}

fn deltas(events: &[(Option<String>, Value)]) -> String {
    events.iter().filter_map(|(n, v)| if n.is_none() { v["delta"].as_str() } else { None }).collect()
}

fn activity(events: &[(Option<String>, Value)]) -> Vec<&Value> {
    events.iter().filter(|(n, _)| n.as_deref() == Some("tool_activity")).map(|(_, v)| v).collect()
}

fn assistant_texts(history: &[(String, String)]) -> Vec<String> {
    history.iter().filter(|(r, _)| r == "assistant").map(|(_, t)| t.clone()).collect()
}

/// Assistant rows only: the scripted user prompt itself contains the interim text.
fn has_text(history: &[(String, String)], needle: &str) -> bool {
    history.iter().any(|(role, t)| role == "assistant" && t.contains(needle))
}

#[test]
fn a_default_instance_and_a_non_declaring_adapter_are_unchanged() -> Result<()> {
    let env = Env::start("co-default", false, None, "", "")?;
    let (conv, events) = env.turn(NARRATED_CALL, None)?;
    let end = done(&events)?["text"].as_str().unwrap_or_default().to_string();
    assert!(end.starts_with(INTERIM) && end.contains("tool result received:"), "the End joins every call's text: {end:?}");
    assert_eq!(deltas(&events), end, "the chunks are streamed and add up to the End: {events:?}");
    assert!(activity(&events).is_empty(), "no tool activity without a declaration: {events:?}");
    let history = env.history(&conv)?;
    assert!(has_text(&history, INTERIM), "narrated history keeps the interim row: {history:?}");
    Ok(())
}

#[test]
fn a_final_declaration_gets_no_chunks_and_only_the_last_calls_text() -> Result<()> {
    let env = Env::start("co-final", false, Some(json!({"reply_max": "narrated"})), "final", "")?;
    let (conv, events) = env.turn(NARRATED_CALL, None)?;
    let end = done(&events)?["text"].as_str().unwrap_or_default().to_string();
    assert!(end.starts_with("tool result received:"), "the End is the final text: {end:?}");
    assert!(!end.contains(INTERIM), "the interim text is withheld: {end:?}");
    assert_eq!(deltas(&events), "", "final sends no chunks even to a streaming adapter: {events:?}");
    let history = env.history(&conv)?;
    assert!(has_text(&history, &end), "history shows the final text: {history:?}");
    assert!(!has_text(&history, INTERIM), "history omits the interim row: {history:?}");
    assert_eq!(assistant_texts(&history), vec![end.clone()], "{history:?}");
    Ok(())
}

#[test]
fn a_summary_declaration_gets_the_generated_summary_in_the_end_and_in_history() -> Result<()> {
    let env = Env::start("co-summary", false, Some(json!({"reply_max": "narrated"})), "summary", "")?;
    let (conv, events) = env.turn(NARRATED_CALL, None)?;
    let end = done(&events)?["text"].as_str().unwrap_or_default().to_string();
    assert!(end.starts_with("summary: tool result received:"), "fake-llm's summary of the final reply: {end:?}");
    assert!(!end.contains(INTERIM), "{end:?}");
    assert_eq!(deltas(&events), "", "summary sends no chunks: {events:?}");
    let history = env.history(&conv)?;
    assert!(has_text(&history, &end), "history shows the summary: {history:?}");
    assert_eq!(assistant_texts(&history), vec![end.clone()], "the summary is the only assistant row shown: {history:?}");
    Ok(())
}

#[test]
fn a_summary_ceiling_with_a_failing_summary_call_delivers_the_unavailable_note() -> Result<()> {
    // The adapter declares nothing: `reply_default` (= the ceiling `summary`) applies.
    let env = Env::start("co-summary-fail", false, Some(json!({"reply_max": "summary"})), "", "")?;
    let (conv, events) = env.turn("please REPLY_SUMMARY_FAIL", None)?;
    assert_eq!(done(&events)?["text"], UNAVAILABLE, "{events:?}");
    assert_eq!(deltas(&events), "", "{events:?}");
    let history = env.history(&conv)?;
    assert!(has_text(&history, UNAVAILABLE), "the delivered note is what history shows: {history:?}");
    assert!(!has_text(&history, "echo: please"), "the full reply is not shown under a summary ceiling: {history:?}");
    Ok(())
}

#[test]
fn a_status_declaration_gets_started_and_finished_frames_without_arguments_or_results() -> Result<()> {
    let env = Env::start("co-status", false, Some(json!({"tool_activity_max": "status"})), "", "status")?;
    let (conv, events) = env.turn(PLAIN_CALL, None)?;
    let frames = activity(&events);
    assert_eq!(frames.len(), 2, "STARTED then FINISHED for the one call: {events:?}");
    assert_eq!((frames[0]["phase"].as_str(), frames[1]["phase"].as_str()), (Some("started"), Some("finished")));
    for f in &frames {
        assert_eq!(f["tool"], "http_get", "{f}");
        assert_eq!(f["call_index"], 1, "{f}");
        assert_eq!(f["conversation"], json!(conv), "{f}");
        assert!(f.get("arguments_json").is_none() && f.get("result_text").is_none(), "status carries no detail: {f}");
    }
    assert_eq!(frames[1]["ok"], true, "{}", frames[1]);
    assert!(frames[0].get("ok").is_none() && frames[0].get("code").is_none(), "STARTED carries no outcome: {}", frames[0]);
    let pos = |name: Option<&str>, i: usize| events.iter().enumerate().filter(|(_, (n, _))| n.as_deref() == name).nth(i).map(|(p, _)| p);
    let finished_at = pos(Some("tool_activity"), 1).context("finished frame")?;
    let done_at = events.iter().position(|(_, v)| v.get("done") == Some(&json!(true))).context("done")?;
    assert!(finished_at < done_at, "the frames precede the End: {events:?}");
    Ok(())
}

#[test]
fn detail_is_clamped_to_status_on_an_unverified_instance() -> Result<()> {
    let env = Env::start("co-detail-none", false, Some(json!({"tool_activity_max": "detail"})), "", "detail")?;
    let (_conv, events) = env.turn(PLAIN_CALL, Some("direct"))?;
    let frames = activity(&events);
    assert_eq!(frames.len(), 2, "status frames still arrive: {events:?}");
    for f in &frames {
        assert!(f.get("arguments_json").is_none() && f.get("result_text").is_none(), "verification none clamps detail to status: {f}");
    }
    Ok(())
}

#[test]
fn detail_carries_the_arguments_and_the_result_on_an_attested_instance_in_a_direct_conversation() -> Result<()> {
    let env = Env::start("co-detail-attested", true, Some(json!({"tool_activity_max": "detail"})), "", "detail")?;
    let (_conv, events) = env.turn(PLAIN_CALL, Some("direct"))?;
    let frames = activity(&events);
    assert_eq!(frames.len(), 2, "{events:?}");
    let args = frames[0]["arguments_json"].as_str().unwrap_or_default();
    assert_eq!(serde_json::from_str::<Value>(args).ok(), Some(json!({"path": "/get"})), "the model's arguments at STARTED: {}", frames[0]);
    assert!(frames[0].get("arguments_truncated").is_none(), "{}", frames[0]);
    assert!(!frames[1]["result_text"].as_str().unwrap_or_default().is_empty(), "the guard-vetted result at FINISHED: {}", frames[1]);
    assert_eq!(frames[1]["ok"], true, "{}", frames[1]);
    Ok(())
}

#[test]
fn an_adapter_declaring_nothing_on_a_capped_instance_gets_no_tool_activity() -> Result<()> {
    let env = Env::start("co-undeclared", false, Some(json!({"tool_activity_max": "detail"})), "", "")?;
    let (_conv, events) = env.turn(PLAIN_CALL, Some("direct"))?;
    assert!(activity(&events).is_empty(), "the operator cap alone sends nothing: {events:?}");
    assert!(done(&events)?["text"].as_str().unwrap_or_default().starts_with("tool result received:"), "{events:?}");
    Ok(())
}
