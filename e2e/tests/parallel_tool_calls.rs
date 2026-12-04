// e2e/tests/parallel_tool_calls.rs
//
// Parallel tool calls (docs/specs/2026-11-08-v2-parallel-tool-calls.md section 14): capability-echo's timestamped `sleep` and `sleep_serial`
// tools, driven by fake-llm's `CALL_TOOLS:` directive through channel-http, with echo registered through the real admin
// `registry put capability`. Overlap is proved by the tools' own wall-clock spans (start_ms/end_ms of each call, read back from the
// persisted tool rows), never by a threshold on how long the turn took.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with the coordinator, capability-echo and fake-llm images rebuilt from this
// branch (`bash e2e/build-images.sh --load kubeclaw-e2e`), and must run with `--test-threads=1`.
mod support;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const ADMIN_PASSWORD: &str = "correct-horse-battery-pt-e2e";
const USER: &str = "pt-e2e-user";
/// The native identity channel-http sends as: `seed-e2e-fixture` links only `e2e-user` to the seeded principal, so any other
/// `user` resolves to anonymous and the turn is refused (`anonymous_no_bucket`).
const NATIVE_USER: &str = "e2e-user";
const INSTANCE: &str = "http-e2e-pt";

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|p| p.into_inner())
}

fn temp_file(name: &str, contents: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("kubeclaw-e2e-pt-{name}-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut f| f.write_all(contents.as_bytes()))
        .expect("write temp file");
    path
}

fn put_capability(admin: &AdminSession, body: &Value) -> Result<()> {
    let file = temp_file("body", &body.to_string());
    let result = run_admin_cli(
        &admin.binary,
        &admin.addr,
        &["registry", "put", "capability", "--file", file.to_str().unwrap(), "--token", &admin.token],
        None,
    );
    let _ = std::fs::remove_file(&file);
    let (ok, _out, stderr) = result?;
    if !ok {
        bail!("kubeclaw-admin registry put capability failed: {stderr}");
    }
    Ok(())
}

/// echo with no hooks and the given `parallel_tools` (a PUT is a full replace).
fn echo_manifest(parallel_tools: Value) -> Value {
    json!({"name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"), "endpoint": ECHO_ENDPOINT,
           "credentials": [], "hooks": [], "parallel_tools": parallel_tools})
}

/// On drop, puts the shared `echo` registration back as it was before this file touched it.
struct RestoreEcho {
    binary: std::path::PathBuf,
    addr: String,
    token: String,
    /// `None` = confirmed absent (delete on drop); `Some(m)` = put `m` back.
    original: Option<Value>,
}

impl RestoreEcho {
    fn snapshot(admin: &AdminSession) -> Result<Self> {
        let original = match admin.json(&["registry", "get", "capability", "--name", "echo"]) {
            Ok(mut v) => {
                if let Some(o) = v.as_object_mut() {
                    o.remove("health"); // served, not part of the manifest
                }
                Some(v)
            }
            Err(e) if format!("{e:#}").contains("not found:") => None,
            Err(e) => bail!("snapshot of echo's registration failed; refusing to modify it without a way back: {e:#}"),
        };
        Ok(RestoreEcho { binary: admin.binary.clone(), addr: admin.addr.clone(), token: admin.token.clone(), original })
    }
}

impl Drop for RestoreEcho {
    fn drop(&mut self) {
        let result = match &self.original {
            Some(m) => {
                let file = temp_file("restore", &m.to_string());
                let r = run_admin_cli(
                    &self.binary,
                    &self.addr,
                    &["registry", "put", "capability", "--file", file.to_str().unwrap(), "--token", &self.token],
                    None,
                );
                let _ = std::fs::remove_file(&file);
                r
            }
            None => run_admin_cli(&self.binary, &self.addr, &["registry", "delete", "capability", "--name", "echo", "--token", &self.token], None),
        };
        match result {
            Ok((true, _, _)) => {}
            Ok((false, _, stderr)) => eprintln!("parallel_tool_calls: RESTORING echo's registration was REJECTED, echo may be left modified: {stderr}"),
            Err(e) => eprintln!("parallel_tool_calls: restoring echo's registration failed, echo may be left modified: {e:#}"),
        }
    }
}

fn echo_ready() -> Result<()> {
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    Ok(())
}

/// Registers echo with `parallel_tools`, waits until the registry serves it back AND the database holds it, and starts channel-http.
fn register(admin: &AdminSession, parallel_tools: Value) -> Result<(ChannelHttpProcess, PortForward)> {
    let credential = seed_e2e_fixture_with_capability(INSTANCE, USER, &["capability:echo"], &[("echo", ECHO_ENDPOINT, &[])])?;
    put_capability(admin, &echo_manifest(parallel_tools.clone()))?;
    wait_until(
        "echo's parallel_tools to read back as PUT",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || {
            let got = admin.json(&["registry", "get", "capability", "--name", "echo"])?;
            Ok((got["parallel_tools"] == parallel_tools).then_some(()))
        },
        || format!("{:?}", admin.json(&["registry", "get", "capability", "--name", "echo"]).map(|v| v["parallel_tools"].clone())),
    )?;
    let stored = psql_scalar("SELECT parallel_tools::text FROM capability_manifest WHERE name = 'echo'")?;
    ensure!(serde_json::from_str::<Value>(&stored)? == parallel_tools, "the column holds {stored}, expected {parallel_tools}");
    let credential_file = temp_file(&format!("{INSTANCE}-credential"), &credential);
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(&channel_http_binary()?, &format!("http://127.0.0.1:{}", coord_pf.local_port), INSTANCE, &credential_file)?;
    Ok((adapter, coord_pf))
}

/// One persisted tool row of a conversation: the `tool_use_id` it answers and the span `sleep` reported.
#[derive(Debug)]
struct Span {
    id: String,
    start_ms: u64,
    end_ms: u64,
}

/// The `tool` rows of `conv` in row order, as spans; also asserts the assistant row carried exactly `n` `tool_use` blocks.
fn spans(conv: &str, n: usize, end: &Value) -> Result<Vec<Span>> {
    let tool_rows: Value = serde_json::from_str(&psql_scalar(&format!(
        "SELECT coalesce(json_agg(m.content ORDER BY m.id), '[]'::json)::text FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = 'tool'"
    ))?)?;
    let uses = psql_scalar(&format!(
        "SELECT coalesce(max(jsonb_array_length(m.content)), 0) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = 'assistant' AND m.content::text LIKE '%tool_use%'"
    ))?;
    ensure!(uses.trim() == n.to_string(), "the assistant row should carry exactly {n} tool_use blocks, found {uses}; the turn ended with {end}");
    let rows = tool_rows.as_array().ok_or_else(|| anyhow!("tool rows are not an array"))?;
    ensure!(rows.len() == n, "expected {n} tool rows, found {}: {tool_rows}; the turn ended with {end}", rows.len());
    rows.iter()
        .map(|content| {
            let block = &content[0];
            let id = block["tool_use_id"].as_str().context("tool_use_id")?.to_string();
            let inner: Value = serde_json::from_str(block["content"].as_str().context("tool result text")?).context("the sleep result is JSON")?;
            Ok(Span { id, start_ms: inner["start_ms"].as_u64().context("start_ms")?, end_ms: inner["end_ms"].as_u64().context("end_ms")? })
        })
        .collect()
}

fn directive(calls: &[(&str, u64)]) -> String {
    let items: Vec<Value> = calls.iter().map(|(name, ms)| json!({"name": name, "input": {"ms": ms}})).collect();
    format!("CALL_TOOLS:{}", Value::Array(items))
}

fn overlap(a: &Span, b: &Span) -> bool {
    a.start_ms < b.end_ms && b.start_ms < a.end_ms
}

/// R7: the same two-call batch is run twice. With `echo` registered WITHOUT `parallel_tools` the calls run one after another; with
/// `parallel_tools: ["sleep"]` they overlap. Both runs: exactly two `tool_use` blocks, rows in call order.
#[test]
fn two_sleep_calls_overlap_only_when_the_capability_lists_the_tool() -> Result<()> {
    let _s = serial();
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("pt-admin-overlap", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin)?;
    let batch = directive(&[("echo__sleep", 4000), ("echo__sleep", 4000)]);

    let (adapter, _pf) = register(&admin, json!([]))?;
    let conv = unique("pt-conv-serial");
    let end = adapter.say_done(NATIVE_USER, &conv, &batch, &unique("k"))?;
    let s = spans(&conv, 2, &end)?;
    assert_eq!(s.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["toolu_fake_01", "toolu_fake_02"], "rows in call order");
    assert!(s[0].end_ms <= s[1].start_ms, "not listed: the second call starts after the first ended: {s:?}");
    drop(adapter);

    let (adapter, _pf) = register(&admin, json!(["sleep"]))?;
    let conv = unique("pt-conv-parallel");
    let end = adapter.say_done(NATIVE_USER, &conv, &batch, &unique("k"))?;
    let s = spans(&conv, 2, &end)?;
    assert_eq!(s.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["toolu_fake_01", "toolu_fake_02"], "rows in call order");
    assert!(overlap(&s[0], &s[1]), "listed: the two calls overlapped: {s:?}");
    Ok(())
}

/// `[sleep, sleep_serial, sleep]` with `parallel_tools: ["sleep"]`: the unlisted call is a barrier. It starts after call 1 ended, call 3
/// starts after it ended, and the rows are in call order.
#[test]
fn a_mixed_batch_serialises_around_the_barrier_and_keeps_call_order() -> Result<()> {
    let _s = serial();
    ensure_control_plane()?;
    echo_ready()?;
    let admin = admin_session("pt-admin-mixed", ADMIN_PASSWORD)?;
    let _restore = RestoreEcho::snapshot(&admin)?;
    let (adapter, _pf) = register(&admin, json!(["sleep"]))?;
    let conv = unique("pt-conv-mixed");
    let end = adapter.say_done(NATIVE_USER, &conv, &directive(&[("echo__sleep", 1500), ("echo__sleep_serial", 1500), ("echo__sleep", 1500)]), &unique("k"))?;
    let s = spans(&conv, 3, &end)?;
    assert_eq!(s.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["toolu_fake_01", "toolu_fake_02", "toolu_fake_03"]);
    assert!(s[0].end_ms <= s[1].start_ms, "the barrier starts after call 1 ended: {s:?}");
    assert!(s[1].end_ms <= s[2].start_ms, "call 3 starts after the barrier ended: {s:?}");
    Ok(())
}
