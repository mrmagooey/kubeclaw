// e2e/tests/tool_output_rules.rs
//
// Tool output defences (docs/specs/2026-11-29-v2-tool-output-rules.md) against the real cluster and the real
// `reference/channel-http`. Needs a cluster built from THIS branch (`cd e2e && ./cluster-up.sh` or cluster-refresh.sh) and
// `--test-threads=1`. fake-llm scripts the model: `CALL_TOOL:<tool>:<json>` makes the turn call the registry tool and the reply
// echoes the tool result as the model saw it ("tool result received: ...").
//
// One test function runs the scenarios in sequence on one instance:
// (a) redaction: a regex rule scoped to `http_get` redacts a secret-shaped string that the real `tool-http-get` fetched from the
//     existing `echo-upstream` go-httpbin (it echoes query arguments, so no new manifest); the reply and the model's view carry
//     `[redacted: <label>]` and never the string; the activity stream (detail level) shows `tool.finished` with
//     `filtered: "redacted"` and the redacted `result_text`; an `authz_audit` row `tool_output_rule:<name>` records the hit and the
//     rule's `hits` counter rises; after DELETE the next call is unfiltered.
// (b) cap: a fixture tool (`cap_get`, same image, a 256Mi limit spliced through `tool.resources`) whose log is a few KiB over
//     `KUBECLAW_TOOL_OUTPUT_MAX_BYTES` (default 8 MiB; kept under the kubelet's 10 MiB rotation) fails with "tool output too
//     large" and the typed failure `tool_unavailable`; a small response from the same tool is the positive control.
// (c) admin API and CLI: `kubeclaw-admin tool-output-rule put/ls/get/delete` round trip, a role holding only
//     `read admin:tool_output_rules` gets 403 on PUT and 200 on GET, and the PUT left an `authz_audit` row.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const INSTANCE: &str = "tor-http";
const OWNER: &str = "tor-owner";
const OWNER_PW: &str = "tooloutput-owner-password-1";
const READER: &str = "tor-reader";
const READER_PW: &str = "tooloutput-reader-password-1";
const ROLE: &str = "tor-rule-reader";
const ADMIN: &str = "tooloutput-admin";
const ADMIN_PW: &str = "tooloutput-admin-pw-1";
const NATIVE_USER: &str = "e2e-user";
const BUDGET: Duration = Duration::from_secs(90);
const RULE: &str = "e2e-tor-secret";
const CLI_RULE: &str = "e2e-tor-cli";
const LABEL: &str = "E2E Secret";
/// The default of `KUBECLAW_TOOL_OUTPUT_MAX_BYTES`; the cluster under test runs with the default.
const CAP: usize = 8 * 1024 * 1024;
/// How far past the cap the fixture's log goes. The kubelet rotates container logs at 10 MiB, so the margin stays small.
const OVER_CAP: usize = 2048;

struct Cleanup;

impl Cleanup {
    fn sweep() {
        for sql in [
            "DELETE FROM tool_output_rule WHERE name LIKE 'e2e-tor-%'".to_string(),
            "DELETE FROM authz_audit WHERE resource LIKE 'tool_output_rule:e2e-tor-%'".to_string(),
            format!("UPDATE channel_instance SET output = '{{}}'::jsonb WHERE id = '{INSTANCE}'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{INSTANCE}'"),
            format!("DELETE FROM role WHERE name = '{ROLE}'"),
            format!("DELETE FROM \"user\" WHERE username = '{READER}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("tool_output_rules cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

fn authenticate(addr: &str, user: &str, pw: &str) -> Result<String> {
    let resp = reqwest::blocking::Client::new()
        .post(format!("{addr}/authenticate"))
        .json(&json!({"type": "local", "username": user, "password": pw}))
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST /authenticate")?;
    ensure!(resp.status().is_success(), "login as {user}: HTTP {}", resp.status());
    Ok(resp.json::<Value>()?["token"].as_str().context("no token in /authenticate")?.to_string())
}

fn open_stream(addr: &str, token: &str) -> SseCollector {
    SseCollector::start(
        reqwest::blocking::Client::new()
            .get(format!("{addr}/v1/activity/events"))
            .bearer_auth(token)
            .timeout(Duration::from_secs(900)),
    )
}

/// An authenticated request to the admin listener; returns the status and the JSON body (Null when there is none).
fn http(addr: &str, token: &str, method: reqwest::Method, path: &str, body: Option<&Value>) -> Result<(u16, Value)> {
    let mut req = reqwest::blocking::Client::new()
        .request(method, format!("{addr}{path}"))
        .bearer_auth(token)
        .timeout(Duration::from_secs(30));
    if let Some(b) = body {
        req = req.json(b);
    }
    let resp = req.send().with_context(|| format!("request {path}"))?;
    let status = resp.status().as_u16();
    Ok((status, resp.json().unwrap_or(Value::Null)))
}

fn rule_body(name: &str, value: &str, tools: &[&str]) -> Value {
    json!({
        "name": name,
        "matcher": {"kind": "regex", "value": value},
        "action": "redact",
        "tools": tools,
        "label": LABEL,
    })
}

fn count(sql: &str) -> Result<i64> {
    psql_scalar(sql)?.parse().with_context(|| format!("count for {sql}"))
}

fn wait_kind(sse: &SseCollector, turn: &str, kind: &str) -> Result<Value> {
    wait_until(
        &format!("{kind} of turn {turn}"),
        BUDGET,
        Duration::from_millis(200),
        || {
            Ok(sse
                .events()
                .into_iter()
                .map(|(_, d)| d)
                .find(|d| d["turn_id"] == turn && d["kind"] == kind))
        },
        || format!("{:?}", sse.events()),
    )
}

fn wait_turn_started(sse: &SseCollector, conv: &str) -> Result<String> {
    wait_until(
        "turn.started of the conversation",
        BUDGET,
        Duration::from_millis(200),
        || {
            Ok(sse
                .events()
                .into_iter()
                .find(|(n, d)| n == "turn.started" && d["turn"]["conversation_ref"] == conv)
                .and_then(|(_, d)| d["turn_id"].as_str().map(str::to_string)))
        },
        || format!("{:?}", sse.events()),
    )
}

/// The `numbytes` that makes `tool-http-get`'s whole log `CAP + OVER_CAP` bytes: the log is the one-line JSON result and a newline,
/// and `/drip` answers `numbytes` single-byte characters that need no JSON escaping.
fn drip_bytes() -> Result<usize> {
    let framing = serde_json::to_string(&json!({"content": [{"type": "text", "text": ""}], "isError": false}))?.len() + 1;
    Ok(CAP + OVER_CAP - framing)
}

#[test]
fn tool_output_rules_redact_cap_and_administer() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    Cleanup::sweep();
    let _cleanup = Cleanup;

    let grants = ["tool:http_get", "tool:cap_get"];
    let credential = seed_e2e_fixture_with_capability_and(
        INSTANCE,
        OWNER,
        &grants,
        &[],
        &[
            "--grant-tool",
            "http_get",
            "--register-tool",
            "http_get:tool-http-get:e2e:echo-passthrough",
            "--grant-tool",
            "cap_get",
            "--register-tool",
            "cap_get:tool-http-get:e2e:echo-passthrough",
            "--register-tool-resources",
            "cap_get:{\"limits\":{\"memory\":\"256Mi\"}}",
        ],
    )?;
    let credential_file = write_temp_credential("tool-output-rules", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start_with_env(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        INSTANCE,
        &credential_file,
        &[("KUBECLAW_CHANNEL_DECLARE_TOOL_EVENTS", "true")],
    )?;

    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let addr = admin.addr.clone();
    let tok = admin.token.as_str();
    let cli = |args: &[&str], stdin: Option<&str>| run_admin_cli(&admin.binary, &admin.addr, args, stdin);

    // The owner watches the activity stream at detail level; the reader holds only `read admin:tool_output_rules`.
    let (ok, _, err) = cli(&["user", "set-password", "--username", OWNER, "--token", tok], Some(&format!("{OWNER_PW}\n")))?;
    ensure!(ok, "set-password for {OWNER}: {err}");
    let (ok, _, err) = cli(
        &["user", "create", "--username", READER, "--password-stdin", "--token", tok],
        Some(&format!("{READER_PW}\n")),
    )?;
    ensure!(ok, "user create {READER}: {err}");
    let role = std::env::temp_dir().join(format!("{ROLE}-{}.json", std::process::id()));
    std::fs::write(&role, json!({"permissions": [{"verb": "read", "resource": "admin:tool_output_rules"}]}).to_string())?;
    let (ok, _, err) = cli(&["role", "put", ROLE, "--file", role.to_str().unwrap(), "--token", tok], None)?;
    let _ = std::fs::remove_file(&role);
    ensure!(ok, "role put: {err}");
    let (ok, _, err) = cli(
        &["binding", "create", "--role", ROLE, "--subject-kind", "user", "--subject", READER, "--token", tok],
        None,
    )?;
    ensure!(ok, "binding create: {err}");
    let mut instance = admin.json(&["channel-instance", "get", INSTANCE])?;
    instance
        .as_object_mut()
        .context("the instance is not an object")?
        .insert("output".into(), json!({"activity_detail": true}));
    let path = std::env::temp_dir().join(format!("{}.json", unique("tor-instance")));
    std::fs::write(&path, serde_json::to_vec(&instance)?)?;
    let (ok, _, err) = cli(&["channel-instance", "put", "--file", path.to_str().unwrap(), "--token", tok], None)?;
    let _ = std::fs::remove_file(&path);
    ensure!(ok, "channel-instance put: {err}");

    let owner_tok = authenticate(&addr, OWNER, OWNER_PW)?;
    let reader_tok = authenticate(&addr, READER, READER_PW)?;
    let sse = open_stream(&addr, &owner_tok);
    sse.wait_event("snapshot", 0, BUDGET).context("owner stream snapshot")?;

    // (a) redaction.
    let secret = format!("kcsecret-{}", unique("s").chars().filter(char::is_ascii_alphanumeric).take(12).collect::<String>().to_lowercase());
    let pattern = "kcsecret-[a-z0-9]{12}";
    ensure!(
        regex_like_matches(&secret),
        "the generated secret {secret} must match {pattern}; widen the generator"
    );
    let (status, body) = http(&addr, tok, reqwest::Method::PUT, &format!("/admin/tool-output-rules/{RULE}"), Some(&rule_body(RULE, pattern, &["http_get"])))?;
    ensure!(status == 201 && body["warnings"].is_array(), "PUT rule: HTTP {status} {body}");
    let call = format!("CALL_TOOL:http_get:{{\"path\":\"/get?m={secret}\"}}");
    let conv = unique("tor-conv");
    let h = adapter.say_in_background(NATIVE_USER, &conv, &call, &unique("tor-key"));
    let turn = wait_turn_started(&sse, &conv)?;
    let finished = wait_kind(&sse, &turn, "tool.finished")?;
    let reply = h.join().map_err(|_| anyhow::anyhow!("turn thread panicked"))??;
    let marker = format!("[redacted: {LABEL}]");
    ensure!(reply.contains(&marker) && !reply.contains(&secret), "the reply must carry the marker and not the secret: {reply}");
    ensure!(finished["filtered"] == "redacted", "tool.finished filtered: {finished}");
    let shown = finished["result_text"].as_str().unwrap_or_default();
    ensure!(shown.contains(&marker) && !shown.contains(&secret), "the activity result_text must be the redacted text: {finished}");
    ensure!(
        count(&format!("SELECT count(*) FROM authz_audit WHERE resource = 'tool_output_rule:{RULE}' AND verb = 'invoke'"))? >= 1,
        "no hit audit row for {RULE}"
    );
    ensure!(
        count(&format!("SELECT count(*) FROM authz_audit WHERE resource = 'tool_output_rule:{RULE}' AND verb = 'admin' AND reason = 'created'"))? == 1,
        "no PUT audit row for {RULE}"
    );
    let (status, body) = http(&addr, tok, reqwest::Method::GET, &format!("/admin/tool-output-rules/{RULE}"), None)?;
    ensure!(status == 200 && body["hits"].as_u64().unwrap_or(0) >= 1, "hits after a hit: HTTP {status} {body}");
    // The secret is nowhere in the audit rows.
    ensure!(
        count(&format!("SELECT count(*) FROM authz_audit WHERE reason LIKE '%{secret}%' OR resource LIKE '%{secret}%'"))? == 0,
        "the matched text reached an audit row"
    );
    let (status, _) = http(&addr, tok, reqwest::Method::DELETE, &format!("/admin/tool-output-rules/{RULE}"), None)?;
    ensure!(status == 204, "DELETE rule: HTTP {status}");
    let reply = adapter.say(NATIVE_USER, &unique("tor-conv"), &call, &unique("tor-key"))?;
    ensure!(reply.contains(&secret) && !reply.contains(&marker), "after DELETE the result is unfiltered: {reply}");

    // (b) the cap.
    let n = drip_bytes()?;
    let done = adapter.say_done(
        NATIVE_USER,
        &unique("tor-conv"),
        &format!("CALL_TOOL:cap_get:{{\"path\":\"/drip?numbytes={n}&duration=0\"}}"),
        &unique("tor-key"),
    )?;
    let text = done["text"].as_str().unwrap_or_default();
    ensure!(text.contains("tool output too large"), "the reply must say the output was too large: {done}");
    let failures = done["tool_failures"].as_array().cloned().unwrap_or_default();
    ensure!(
        failures.len() == 1 && failures[0]["tool"] == "cap_get" && failures[0]["code"] == "tool_unavailable",
        "the typed failure must be tool_unavailable: {done}"
    );
    let ok_done = adapter.say_done(
        NATIVE_USER,
        &unique("tor-conv"),
        "CALL_TOOL:cap_get:{\"path\":\"/drip?numbytes=1000&duration=0\"}",
        &unique("tor-key"),
    )?;
    ensure!(
        ok_done["tool_failures"].is_null() && ok_done["text"].as_str().is_some_and(|t| t.contains("tool result received:")),
        "a small response from the same tool must succeed: {ok_done}"
    );

    // (c) CLI round trip and the read-only role.
    let file = std::env::temp_dir().join(format!("{}.json", unique("tor-rule")));
    std::fs::write(&file, rule_body(CLI_RULE, "cli-secret-[a-z]{6}", &["*"]).to_string())?;
    let (ok, out, err) = cli(&["tool-output-rule", "put", "--file", file.to_str().unwrap(), "--token", tok], None)?;
    let _ = std::fs::remove_file(&file);
    ensure!(ok, "tool-output-rule put: {err} {out}");
    let listed = admin.json(&["tool-output-rule", "ls"])?;
    ensure!(listed.to_string().contains(CLI_RULE), "tool-output-rule ls lacks {CLI_RULE}: {listed}");
    let got = admin.json(&["tool-output-rule", "get", CLI_RULE])?;
    ensure!(got["name"] == CLI_RULE && got["matcher"]["kind"] == "regex" && got["hits"] == 0, "tool-output-rule get: {got}");
    ensure!(
        count(&format!("SELECT count(*) FROM authz_audit WHERE resource = 'tool_output_rule:{CLI_RULE}' AND verb = 'admin'"))? == 1,
        "the CLI PUT left no audit row"
    );
    let (status, body) = http(&addr, &reader_tok, reqwest::Method::GET, &format!("/admin/tool-output-rules/{CLI_RULE}"), None)?;
    ensure!(status == 200, "a reader may GET: HTTP {status} {body}");
    let (status, body) = http(
        &addr,
        &reader_tok,
        reqwest::Method::PUT,
        &format!("/admin/tool-output-rules/{CLI_RULE}"),
        Some(&rule_body(CLI_RULE, "other-[a-z]{6}", &["*"])),
    )?;
    ensure!(status == 403 && body["code"] == "forbidden", "a read-only role must not PUT: HTTP {status} {body}");
    let (ok, out, err) = cli(&["tool-output-rule", "delete", CLI_RULE, "--token", tok], None)?;
    ensure!(ok, "tool-output-rule delete: {err} {out}");
    let (status, _) = http(&addr, tok, reqwest::Method::GET, &format!("/admin/tool-output-rules/{CLI_RULE}"), None)?;
    ensure!(status == 404, "deleted rule still readable: HTTP {status}");
    Ok(())
}

/// `kcsecret-[a-z0-9]{12}` without a regex dependency.
fn regex_like_matches(s: &str) -> bool {
    s.strip_prefix("kcsecret-")
        .is_some_and(|rest| rest.len() == 12 && rest.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
}
